// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! CrabServer knows the files before it starts transferring any media bytes.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use crab_core::config::{set_current, AppOptions};
use crab_tracks::tracks::{db, index, workflow};
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct Server {
    hash: String,
    on_demand: bool,
    gets: AtomicUsize,
    probes: AtomicUsize,
    removals: AtomicUsize,
}

async fn torrents(State(server): State<Arc<Server>>, Json(body): Json<Value>) -> Json<Value> {
    match body["action"].as_str().unwrap() {
        "list" => Json(json!([])),
        "add" => {
            assert_eq!(body["save_to_db"], false);
            assert_eq!(body["category"], "crabindex");
            Json(json!({ "hash": server.hash }))
        }
        "get" => {
            let previous = server.gets.fetch_add(1, Ordering::SeqCst);
            let started = !server.on_demand && previous > 0;
            Json(json!({
                "hash": server.hash,
                "stat": 3,
                "bytes_read": if started { 524288 } else { 0 },
                "connected_seeders": i32::from(started),
                "file_stats": [
                    { "id": 1, "path": "trailer.mkv", "length": 10000000 },
                    { "id": 2, "path": "movie.mkv", "length": 9000000 }
                ]
            }))
        }
        "rem" => {
            assert_eq!(body["hash"], server.hash);
            server.removals.fetch_add(1, Ordering::SeqCst);
            Json(json!({}))
        }
        other => panic!("unexpected action {other}"),
    }
}

async fn probe(
    State(server): State<Arc<Server>>,
    Path((hash, id)): Path<(String, i32)>,
) -> Json<Value> {
    assert!(hash.eq_ignore_ascii_case(&server.hash));
    assert_eq!(id, 2);
    server.probes.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "streams": [{ "index": 1, "codec_type": "audio", "codec_name": "aac" }] }))
}

async fn check_server(name: &'static str, echo: &'static str, on_demand: bool) {
    let server = Arc::new(Server {
        hash: format!("{:040x}", rand::random::<u128>()),
        on_demand,
        gets: AtomicUsize::new(0),
        probes: AtomicUsize::new(0),
        removals: AtomicUsize::new(0),
    });
    let app = Router::new()
        .route(
            "/ts/ffp/status",
            get(move || async move { ([("server", name)], Json(json!({ "available": true }))) }),
        )
        .route(
            "/ts/echo",
            get(move |headers: HeaderMap| async move {
                assert!(headers["authorization"].as_bytes().starts_with(b"Basic "));
                echo
            }),
        )
        .route("/ts/torrents", post(torrents))
        .route("/ts/ffp/:hash/:id", get(probe))
        .with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    set_current(AppOptions {
        tracks: true,
        tsuri: vec![format!("http://user:pass@{addr}/ts")],
        tracksminbufferkb: 512,
        trackspeerwaittimeout: 30,
        ..Default::default()
    });
    let magnet = format!("magnet:?xt=urn:btih:{}", server.hash);
    tokio::time::timeout(
        Duration::from_secs(5),
        workflow::add(&magnet, 0, None, None, 2, 1),
    )
    .await
    .expect("an on-demand transfer cannot start before /ffp");

    let gets = server.gets.load(Ordering::SeqCst);
    if on_demand {
        assert_eq!(gets, 1, "reuse the file list without waiting for peers");
    } else {
        assert!(gets > 1, "TorrServer must still wait for download progress");
    }
    assert_eq!(server.probes.load(Ordering::SeqCst), 1);
    assert_eq!(server.removals.load(Ordering::SeqCst), 1);
    assert!(index::contains(&server.hash));
    db::DATABASE.remove(&server.hash);
    let streams = db::get(&magnet, None, false).unwrap();
    assert_eq!(streams[0].codec_type.as_deref(), Some("audio"));
}

// Keep the process-wide config and working directory isolated in this test binary.
#[tokio::test]
async fn probe_after_metadata_only_for_recognized_crabserver() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-tracks-server-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    check_server("CrabServer", "", true).await;
    check_server("nginx", "1.2 CrabServer 0.3.9", true).await;
    check_server("nginx", "MatriX.152", false).await;

    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
