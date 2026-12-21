// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Exercise the real workers against a loopback host and a temporary FileDB.

mod common;

use axum::extract::{Query, State};
use axum::http::{header::RETRY_AFTER, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Json, Router};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_ops::sync::{check, cron, keys, peers};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const STAMP: i64 = 133_590_888_001_234_567;
const KEY: &str = "local-test-key";
const PAUSE: &str = "Data/temp/sync_retry.json";

#[derive(Default)]
struct Host {
    requests: Vec<String>,
    reject: Option<StatusCode>,
    bb_response: Option<Value>,
    delay_first_conf: bool,
}

type Shared = Arc<Mutex<Host>>;

fn row(name: &str, id: i32) -> TorrentDetails {
    let url = format!("https://example.test/torrent/{id}");
    let mut row = TorrentDetails::new("rutor", &["movie"], &url, name);
    row.name = name.to_owned();
    row.originalname = row.name.clone();
    row.magnet = format!("magnet:?xt=urn:btih:{id:040x}");
    row
}

async fn conf(State(host): State<Shared>, headers: HeaderMap) -> Response {
    assert_eq!(headers[keys::KEY_HEADER], KEY);
    assert!(headers.contains_key(peers::VERSION_HEADER));
    assert!(headers.contains_key(peers::STATUS_HEADER));
    let delay = {
        let mut host = host.lock();
        host.requests.push("conf".into());
        std::mem::take(&mut host.delay_first_conf)
    };
    if delay {
        sleep(Duration::from_millis(450)).await;
        return (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "1")]).into_response();
    }
    Json(json!({"fbd": true, "spidr": true, "trackers": ["rutor"]})).into_response()
}

async fn digest(State(host): State<Shared>) -> Json<Value> {
    host.lock().requests.push("digest".into());
    Json(json!({
        "count": 3,
        "buckets": [["aa:aa", STAMP], ["bb:bb", STAMP + 1], ["cc:cc", STAMP + 2]]
    }))
}

async fn page(
    State(host): State<Shared>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    let mode = if params.contains_key("spidr") {
        "spidr"
    } else {
        assert_eq!(params["time"], "123");
        assert_eq!(params["start"], "100");
        "torrents"
    };
    host.lock().requests.push(mode.into());
    let collections: Vec<_> = ["bb:bb", "cc:cc"]
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let url = format!("https://example.test/torrent/{}", 20 + index);
            json!({
                "Key": key,
                "Value": {
                    "fileTime": STAMP + 10 + index as i64,
                    "torrents": { (url.clone()): { "url": url, "sid": 5 } }
                }
            })
        })
        .collect();
    Json(json!({"nextread": true, "countread": 2, "collections": collections}))
}

async fn bucket(
    State(host): State<Shared>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(headers[keys::KEY_HEADER], KEY);
    assert_eq!(params["exact"], "true");
    let key = &params["key"];
    let mut host = host.lock();
    host.requests.push(key.clone());
    if key == "bb:bb" {
        if let Some(response) = &host.bb_response {
            return Json(response.clone()).into_response();
        }
        if let Some(status) = host.reject {
            if status == StatusCode::FORBIDDEN {
                return status.into_response();
            }
            return (status, [(RETRY_AFTER, "2")], "deferred").into_response();
        }
    }
    let name = key.split(':').next().unwrap();
    let id = match name {
        "aa" => 1,
        "bb" => 2,
        "cc" => 3,
        _ => panic!("unexpected key {key}"),
    };
    let mut item = row(name, id);
    item.sid = 7;
    // An older host can ignore exact=true and send an unrelated substring match first.
    Json(json!([
        {"Key": format!("other{key}"), "value": null},
        {"Key": key, "value": {(item.url.clone()): item}}
    ]))
    .into_response()
}

// Advance only the worker's startup delay. HTTP, pacing and shutdown use real time.
async fn start_worker(
    worker: impl std::future::Future<Output = ()> + Send + 'static,
    seconds: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::time::pause();
    let task = tokio::spawn(worker);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
    task
}

async fn wait_for_report() -> Value {
    timeout(Duration::from_secs(8), async {
        loop {
            if let Some(report) = check::last_report() {
                break report;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("integrity report")
}

async fn check_once() -> Value {
    let _ = fs::remove_file(check::REPORT_PATH);
    assert_eq!(check::start_now(), "ok");
    let ct = CancellationToken::new();
    let task = start_worker(check::run_worker(ct.clone()), 31).await;
    let report = wait_for_report().await;
    ct.cancel();
    task.await.unwrap();
    report
}

fn file_time(key: &str) -> i64 {
    fdb::MASTER_DB.get(key).unwrap().fileTime
}

fn pause() -> Option<Value> {
    serde_json::from_slice(&fs::read(PAUSE).ok()?).ok()
}

async fn run_until_refused(host: &Shared, mode: &str, status: StatusCode) {
    host.lock().requests.clear();
    host.lock().reject = Some(status);
    let ct = CancellationToken::new();
    let task = if mode == "spidr" {
        start_worker(cron::spidr(ct.clone()), 1201).await
    } else {
        start_worker(cron::torrents(ct.clone()), 21).await
    };
    timeout(Duration::from_secs(5), async {
        while !pause().is_some_and(|p| p["status"] == status.as_u16()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker recorded a refusal");
    // Allow time for any accidental request for cc:cc or the next feed page.
    sleep(Duration::from_millis(350)).await;
    ct.cancel();
    task.await.unwrap();
    assert_eq!(host.lock().requests, ["conf", mode, "bb:bb"]);
    assert_eq!(fs::read_to_string(cron::LAST_SYNC_PATH).unwrap(), "123");
    assert_eq!(fs::read_to_string(cron::STAR_SYNC_PATH).unwrap(), "100");
    assert_eq!(file_time("bb:bb"), STAMP + 1);
    assert_eq!(file_time("cc:cc"), STAMP + 2);
}

async fn serve(host: &Shared) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/sync/conf", get(conf))
        .route("/sync/fdb/digest", get(digest))
        .route("/sync/fdb/torrents", get(page))
        .route("/sync/fdb", get(bucket))
        .with_state(host.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    set_current(AppOptions {
        syncapi: Some(format!("{address}/")),
        syncKey: Some(KEY.into()),
        timeSyncSpidr: 20,
        ..Default::default()
    });
    (address, server)
}

// Keep the first host alive. Its 403 must not prevent use of another syncapi.
async fn check_concurrent_start_and_scheduled_resume() {
    let host = Shared::default();
    host.lock().delay_first_conf = true;
    let (_, server) = serve(&host).await;
    fs::remove_file(check::REPORT_PATH).unwrap();
    assert_eq!(check::start_now(), "ok");
    let ct = CancellationToken::new();
    let shutdown = ct.clone();
    let workers = start_worker(
        async move {
            tokio::join!(
                cron::run_worker(shutdown.clone()),
                check::run_worker(shutdown)
            );
        },
        1201,
    )
    .await;

    let report = wait_for_report().await;
    assert!(report["error"].as_str().unwrap().contains("429"));
    assert_eq!(host.lock().requests, ["conf"]);
    fs::remove_file(check::REPORT_PATH).unwrap();
    sleep(Duration::from_millis(1100)).await;
    // Let only the next 30-second check tick fire. No second button press.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    let report = wait_for_report().await;
    assert_eq!(report["ok"], true);
    assert_eq!(host.lock().requests, ["conf", "conf", "digest"]);
    ct.cancel();
    workers.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_refusal_stops_all_workers_and_only_completed_buckets_are_acknowledged() {
    common::enter_temp_cwd("sync-limits");
    let host = Shared::default();
    host.lock().reject = Some(StatusCode::TOO_MANY_REQUESTS);
    let (address, server) = serve(&host).await;
    fdb::add_or_update(&[row("aa", 1), row("bb", 2), row("cc", 3), row("extra", 4)]);
    let before = [file_time("bb:bb"), file_time("cc:cc")];

    let start = Instant::now();
    let report = check_once().await;
    assert_eq!(host.lock().requests, ["conf", "digest", "aa:aa", "bb:bb"]);
    assert!(start.elapsed() >= Duration::from_millis(740));
    let saved = pause().unwrap();
    assert_eq!(saved["status"], 429);
    assert_eq!(saved["origin"], address);
    assert!(!saved.to_string().contains(KEY));
    assert_eq!(report["ok"], false);
    assert!(report["error"].as_str().unwrap().contains("429"));
    assert_eq!(report["fetchedBuckets"], 1);
    assert_eq!(report["remaining"], 3);
    assert_eq!(file_time("aa:aa"), STAMP);
    assert_eq!([file_time("bb:bb"), file_time("cc:cc")], before);
    assert!(fdb::MASTER_DB.contains_key("extra:extra"));

    host.lock().requests.clear();
    host.lock().reject = None;
    assert_eq!(check_once().await["ok"], false);
    let ct = CancellationToken::new();
    let workers = start_worker(cron::run_worker(ct.clone()), 1201).await;
    sleep(Duration::from_millis(100)).await;
    ct.cancel();
    workers.await.unwrap();
    assert!(host.lock().requests.is_empty());

    // A null response for a known bucket cannot authorise pruning or a new stamp.
    sleep(Duration::from_millis(2050)).await;
    host.lock().bb_response = Some(json!([{"Key": "bb:bb", "value": null}]));
    let report = check_once().await;
    assert_eq!(host.lock().requests, ["conf", "digest", "bb:bb", "cc:cc"]);
    assert_eq!(report["ok"], false);
    assert_eq!(report["remaining"], 2);
    assert_eq!(file_time("bb:bb"), before[0]);
    assert_eq!(file_time("cc:cc"), STAMP + 2);
    assert!(fdb::MASTER_DB.contains_key("extra:extra"));

    host.lock().requests.clear();
    // A real, complete substring match from an older host is still the wrong bucket.
    let mut other = row("otherbb", 42);
    other.originalname = "bb".into();
    host.lock().bb_response = Some(json!([{
        "Key": "otherbb:bb",
        "value": {(other.url.clone()): other}
    }]));
    let report = check_once().await;
    assert_eq!(host.lock().requests, ["conf", "digest", "bb:bb"]);
    assert_eq!(report["ok"], false);
    assert_eq!(report["error"], "incomplete sync bucket response");
    assert_eq!(report["fetchedBuckets"], 0);
    assert_eq!(report["remaining"], 2);
    assert_eq!(file_time("bb:bb"), before[0]);
    assert!(!fdb::MASTER_DB.contains_key("otherbb:bb"));
    assert!(fdb::MASTER_DB.contains_key("extra:extra"));

    host.lock().requests.clear();
    host.lock().bb_response = None;
    // Keep the shard open so reading succeeds but the atomic write fails.
    let shard = fdb::open_write("bb:bb").unwrap();
    let path = fdb::path_db("bb:bb");
    let backup = format!("{path}.bak");
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();
    let report = check_once().await;
    assert_eq!(report["ok"], false);
    assert!(report["error"].as_str().unwrap().contains("save"));
    assert_eq!(report["fetchedBuckets"], 0);
    assert_eq!(report["remaining"], 2);
    assert_eq!(file_time("bb:bb"), before[0]);
    assert!(fdb::MASTER_DB.contains_key("extra:extra"));
    drop(shard);
    fs::remove_dir(&path).unwrap();
    fs::rename(&backup, &path).unwrap();

    host.lock().requests.clear();
    let report = check_once().await;
    assert_eq!(host.lock().requests, ["conf", "digest", "bb:bb"]);
    assert_eq!(report["ok"], true);
    assert_eq!(report["remaining"], 0);
    assert_eq!(file_time("bb:bb"), STAMP + 1);
    let saved = fdb::open_read("bb:bb", false, false);
    assert_eq!(saved["https://example.test/torrent/2"].sid, 7);
    assert_eq!(file_time("cc:cc"), STAMP + 2);
    assert!(!fdb::MASTER_DB.contains_key("extra:extra"));

    fs::write(cron::LAST_SYNC_PATH, "123").unwrap();
    fs::write(cron::STAR_SYNC_PATH, "100").unwrap();
    run_until_refused(&host, "torrents", StatusCode::SERVICE_UNAVAILABLE).await;
    sleep(Duration::from_secs(2)).await;
    run_until_refused(&host, "spidr", StatusCode::FORBIDDEN).await;
    host.lock().requests.clear();
    let report = check_once().await;
    assert!(report["error"].as_str().unwrap().contains("403"));
    assert!(host.lock().requests.is_empty());
    check_concurrent_start_and_scheduled_resume().await;
    server.abort();
}
