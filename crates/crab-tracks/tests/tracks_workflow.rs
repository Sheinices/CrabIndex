// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Exercise the real analyzer, FileDB attempt counter and on-disk track store together.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_tracks::tracks::{db, index, models, paths, remote, workflow};
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

#[derive(Default)]
struct Server {
    has_status: AtomicBool,
    available: AtomicBool,
    deny_add: AtomicBool,
    proxy_404: AtomicBool,
    checks: AtomicUsize,
    adds: AtomicUsize,
    probes: AtomicUsize,
    removals: AtomicUsize,
}

async fn status(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    assert!(headers["authorization"].as_bytes().starts_with(b"Basic "));
    server.checks.fetch_add(1, Ordering::SeqCst);
    if !server.has_status.load(Ordering::SeqCst) {
        return (StatusCode::NOT_FOUND, Json(json!({})));
    }
    let available = server.available.load(Ordering::SeqCst);
    (StatusCode::OK, Json(json!({ "available": available })))
}

async fn torrents(State(server): State<Arc<Server>>, Json(body): Json<Value>) -> Response {
    match body["action"].as_str().unwrap() {
        "list" => Json(json!([])),
        "add" => {
            server.adds.fetch_add(1, Ordering::SeqCst);
            if server.deny_add.load(Ordering::SeqCst) {
                return StatusCode::FORBIDDEN.into_response();
            }
            Json(json!({ "hash": HASH }))
        }
        "get" => Json(json!({
            "hash": HASH,
            "stat": 3,
            "connected_seeders": 3,
            "bytes_read": 111838,
            "file_stats": [{ "id": 1, "path": "movie.mkv", "length": 9000000 }]
        })),
        "rem" => {
            server.removals.fetch_add(1, Ordering::SeqCst);
            Json(json!({}))
        }
        other => panic!("unexpected action {other}"),
    }
    .into_response()
}

async fn probe(
    State(server): State<Arc<Server>>,
    Path((hash, id)): Path<(String, i32)>,
) -> (StatusCode, Json<Value>) {
    assert!(hash.eq_ignore_ascii_case(HASH));
    assert_eq!(id, 1);
    server.probes.fetch_add(1, Ordering::SeqCst);
    if server.proxy_404.load(Ordering::SeqCst) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "proxy error with sensitive-marker" })),
        );
    }
    if !server.available.load(Ordering::SeqCst) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "ffprobe binary not found" })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "streams": [{
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "tags": { "language": "rus" }
            }]
        })),
    )
}

async fn start(server: &Arc<Server>) -> String {
    let app = Router::new()
        .route("/ts/ffp/status", get(status))
        .route("/ts/ffp/:hash/:id", get(probe))
        .route("/ts/torrents", post(torrents))
        .with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://user:private-marker@{addr}/ts")
}

fn configure(servers: &[&str]) {
    set_current(AppOptions {
        tracks: true,
        tracksminbufferkb: 0,
        tsuri: servers.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    });
}

fn attempts(key: &str) -> i32 {
    let rows = fdb::open_read(key, false, false);
    rows.values().next().unwrap().ffprobe_tryingdata
}

// Keep the process-wide config and working directory isolated in this test binary.
#[tokio::test]
async fn unavailable_probe_and_failed_write_do_not_consume_or_reset_attempts() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-tracks-workflow-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    let legacy = Arc::new(Server::default());
    let legacy_url = start(&legacy).await;
    configure(&[&legacy_url]);
    let mut row = TorrentDetails::new("rutracker", &["movie"], "https://example.org/1", "Film");
    row.name = "Film".into();
    row.magnet = format!("magnet:?xt=urn:btih:{HASH}");
    let key = fdb::key_for_torrent(&row.name, &row.originalname);
    fdb::add_or_update(&[&row]);
    fdb::update_torrent_ffprobe_info(&key, &row.magnet, 2, None);
    assert_eq!(attempts(&key), 2);

    // A server without /ffp/status may still report a missing binary on the real probe.
    let analyze = || workflow::add(&row.magnet, 2, Some(&row.types), Some(&key), 2, 3);
    analyze().await;
    assert_eq!(legacy.probes.load(Ordering::SeqCst), 1);
    assert_eq!(legacy.removals.load(Ordering::SeqCst), 1);
    assert_eq!(attempts(&key), 2);
    assert!(!db::has_track_for_torrent(&row));
    let token = CancellationToken::new();
    assert!(remote::select_best_server(&token).await.unwrap().is_none());
    assert_eq!(legacy.checks.load(Ordering::SeqCst), 1);

    // A fresh negative status must exclude only that server, even with concurrent workers.
    let missing = Arc::new(Server::default());
    missing.has_status.store(true, Ordering::SeqCst);
    let missing_url = format!("{}/", start(&missing).await);
    configure(&[&missing_url]);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(remote::select_best_server(&cancelled).await.is_err());
    assert_eq!(missing.checks.load(Ordering::SeqCst), 0);

    let (a, b) = tokio::join!(
        remote::select_best_server(&token),
        remote::select_best_server(&token)
    );
    assert!(a.unwrap().is_none() && b.unwrap().is_none());
    assert_eq!(missing.checks.load(Ordering::SeqCst), 1);

    // A read-only CrabServer account can list torrents, but cannot add or remove them.
    let viewer = Arc::new(Server::default());
    viewer.has_status.store(true, Ordering::SeqCst);
    viewer.available.store(true, Ordering::SeqCst);
    viewer.deny_add.store(true, Ordering::SeqCst);
    let viewer_url = start(&viewer).await;
    configure(&[&viewer_url]);
    analyze().await;
    assert_eq!(viewer.adds.load(Ordering::SeqCst), 1);
    assert_eq!(viewer.probes.load(Ordering::SeqCst), 0);
    assert_eq!(viewer.removals.load(Ordering::SeqCst), 0);
    assert_eq!(attempts(&key), 2);

    // An unrelated 404 must not be reported as a missing executable or disable this server.
    let proxy = Arc::new(Server::default());
    proxy.has_status.store(true, Ordering::SeqCst);
    proxy.available.store(true, Ordering::SeqCst);
    proxy.proxy_404.store(true, Ordering::SeqCst);
    let proxy_url = start(&proxy).await;
    configure(&[&proxy_url]);
    analyze().await;
    assert_eq!(proxy.removals.load(Ordering::SeqCst), 1);
    assert_eq!(attempts(&key), 2);
    let selected = remote::select_best_server(&token).await.unwrap().unwrap();
    assert_eq!(selected, proxy_url);
    remote::release_in_flight(&selected);

    // After the pause the legacy server can serve /ffp even though /ffp/status still gives 404.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    legacy.available.store(true, Ordering::SeqCst);
    configure(&[&missing_url, &legacy_url]);
    fs::create_dir_all("Data").unwrap();
    fs::write(paths::TRACKS_DIR, b"not a directory").unwrap();
    analyze().await;
    assert_eq!(attempts(&key), 2);
    assert!(!db::has_track_for_torrent(&row));
    assert!(!index::contains(HASH));
    assert_eq!(legacy.probes.load(Ordering::SeqCst), 2);

    fs::remove_file(paths::TRACKS_DIR).unwrap();
    analyze().await;
    assert_eq!(legacy.probes.load(Ordering::SeqCst), 3);
    assert_eq!(legacy.removals.load(Ordering::SeqCst), 3);
    assert_eq!(missing.adds.load(Ordering::SeqCst), 0);
    assert_eq!(attempts(&key), 0);
    assert!(index::contains(HASH));
    let path = paths::path_db(HASH, false).unwrap();
    let data = fs::read_to_string(path).unwrap();
    let model = models::parse_ffprobe(&data).unwrap().unwrap();
    let streams = model.streams.unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(
        streams[0].tags.as_ref().unwrap().language.as_deref(),
        Some("rus")
    );
    let logs = fs::read_to_string("Data/log/tracks.log").unwrap();
    assert!(logs.contains("(/ffp/status) не нашёл ffprobe"));
    assert!(logs.contains("(/ffp HTTP 404) не нашёл ffprobe"));
    assert!(logs.contains("HTTP 403"));
    assert!(!logs.contains("Торрент не в категории"));
    assert!(logs.contains("маршрут /ffp/ на прокси"));
    assert!(logs.contains("Не удалось сохранить дорожки"));
    assert!(!logs.contains("private-marker"));
    assert!(!logs.contains("sensitive-marker"));
    assert_eq!(logs.matches("успешно завершен").count(), 1);

    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
