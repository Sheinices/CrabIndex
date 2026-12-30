// SPDX-License-Identifier: AGPL-3.0-or-later

//! Restart a real parser against a loopback HTML-only site. The current page
//! changes while the parser is paused and the old releases disappear entirely.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use chrono::{TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::trackers::ParseAllStarter;
use crab_core::{fdb, net};
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

const HOST: &str = "CRAB_TEST_KINOZAL_HTML_HOST";
const PAUSE: &str = "Data/temp/kinozal-site-pause.json";

#[derive(Default)]
struct Site {
    listings: Mutex<Vec<String>>,
    hashes: Mutex<Vec<i32>>,
}

fn listing_row(id: i32, cat: i32, gb: u8) -> String {
    format!(
        r#"<tr class="bg"><td class="bt"><img src="/pic/cat/{cat}.gif"></td>
        <td class="nam"><a href="/details.php?id={id}" class="r0">Тест {id} / Film {id} / 2026 / HD</a></td>
        <td class="s">{gb} ГБ</td><td class="sl_s">18</td>
        <td class="sl_p">1</td><td class="s">01.02.2026 в 10:30</td></tr>"#
    )
}

async fn browse(
    State(site): State<Arc<Site>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let cat = params.get("c").map(String::as_str).unwrap_or("mixed");
    let mut requests = site.listings.lock();
    requests.push(cat.into());
    let mut html = String::from(r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">"#);
    match (requests.len(), cat) {
        (1, "mixed") => {
            for id in 1001..=1015 {
                html.push_str(&listing_row(id, 37, 1));
            }
        }
        (2, "mixed") => html.push_str(&listing_row(2000, 8, 2)),
        (3, "mixed") => html.push_str(&listing_row(2000, 8, 3)),
        (4, "45") => html.push_str(&listing_row(3000, 45, 4)),
        (5, "46") => return StatusCode::FORBIDDEN.into_response(),
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
    html.push_str("</table>");
    net::cp1251().encode(&html).0.into_owned().into_response()
}

async fn details(
    State(site): State<Arc<Site>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let id = params["id"].parse::<i32>().unwrap();
    let mut hashes = site.hashes.lock();
    hashes.push(id);
    if hashes.len() == 3 {
        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")]).into_response();
    }
    let html = format!("<li>Инфо хеш: {id:040X}</li>");
    net::cp1251().encode(&html).0.into_owned().into_response()
}

async fn parse(host: String) {
    let mut config = AppOptions::default();
    config.Kinozal.host = host;
    config.Kinozal.reqMinute = -1;
    config.Kinozal.cookie = Some("private-cookie".into());
    config.flaresolverr.enable = false;
    config.logParsers = false;
    set_current(config);
    let response = kinozal::parse(0).await;
    let status = kinozal::hash_queue_status(&crab_core::conf().Kinozal)
        .unwrap()
        .unwrap();
    assert_eq!(status.source, "html");
    let public = serde_json::to_value(status).unwrap();
    assert!(!public.to_string().contains("Film"));
    match std::env::var("CRAB_TEST_PHASE").unwrap().as_str() {
        "limited" => {
            assert!(response.contains("HTTP 429"), "{response}");
            assert_eq!(public["pending"], 13);
            assert_eq!(public["lastRun"]["saved"], 2);
            assert_eq!(public["lastRun"]["outcome"], "rateLimited");
            assert!(
                kinozal::Starter.archive_retry_at().unwrap() > Utc::now() + TimeDelta::minutes(59)
            );
        }
        "paused" => {
            assert!(response.starts_with("paused"), "{response}");
            assert_eq!(public["pending"], 13);
        }
        "resumed" => {
            assert!(response.contains("saved=12"), "{response}");
            assert_eq!(public["pending"], 2);
            assert_eq!(public["lastRun"]["attempted"], 12);
            assert_eq!(public["lastRun"]["saved"], 12);
            assert_eq!(kinozal::parse_all_task(), "paused");
        }
        "finished" => {
            assert_eq!(response, "0 - 0\n");
            assert_eq!(public["pending"], 0);
            assert_eq!(public["lastRun"]["saved"], 3);
            assert!(kinozal::Starter.archive_retry_at().is_none());
            let mut count = 0;
            for (key, _) in fdb::master_db_snapshot() {
                for (url, row) in fdb::read_shard(&fdb::path_db(&key)).unwrap() {
                    let id = kinozal::url_id(&url);
                    assert_eq!(row.magnet, format!("magnet:?xt=urn:btih:{id:040X}"));
                    assert_eq!((row.sid, row.pir), (18, 1));
                    if id == 2000 {
                        assert_eq!(row.types, ["movie"]);
                        assert_eq!(row.sizeName, "3 ГБ");
                    } else {
                        assert_eq!(row.types, ["sport"]);
                        assert_eq!(row.sizeName, "1 ГБ");
                    }
                    count += 1;
                }
            }
            assert_eq!(count, 16);
        }
        "partial" => {
            assert!(response.contains("HTTP 403"), "{response}");
            assert!(response.contains("45 - 0\n"), "{response}");
            assert!(response.contains("46 - 0 /"), "{response}");
            assert_eq!(public["pending"], 1);
        }
        _ => unreachable!(),
    }
}

async fn launch(host: &str, dir: &Path, phase: &str) {
    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(dir)
        .env(HOST, host)
        .env("CRAB_TEST_PHASE", phase)
        .output()
        .await
        .unwrap();
    assert!(
        child.status.success(),
        "{phase}: {}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[tokio::test]
async fn html_queue_recovers_after_restart() {
    if let Ok(host) = std::env::var(HOST) {
        parse(host).await;
        return;
    }
    let dir = std::env::temp_dir().join(format!("kinozal-html-{}", rand::random::<u64>()));
    fs::create_dir_all(dir.join("Data/temp")).unwrap();
    let site = Arc::new(Site::default());
    let app = Router::new()
        .route("/browse.php", get(browse))
        .route("/get_srv_details.php", get(details))
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let expired = json!({ "origin": host, "until": Utc::now() - TimeDelta::minutes(30) });
    fs::write(dir.join(PAUSE), expired.to_string()).unwrap();
    launch(&host, &dir, "limited").await;
    launch(&host, &dir, "paused").await;
    assert_eq!(*site.listings.lock(), ["mixed"]);
    assert_eq!(*site.hashes.lock(), [1015, 1014, 1013]);
    let checkpoint = fs::read_dir(dir.join("Data/temp"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("kinozal_hashQueue-")
        })
        .unwrap();
    let raw = fs::read_to_string(&checkpoint).unwrap();
    for secret in ["private-cookie", "http://", "magnet:", "details.php"] {
        assert!(!raw.contains(secret));
    }
    let queue: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(queue["pending"]["1013"]["failures"], 0);
    assert!(queue["pending"]["1014"].is_null());

    let mut pause: Value = serde_json::from_slice(&fs::read(dir.join(PAUSE)).unwrap()).unwrap();
    assert_eq!(pause["status"], 429);
    pause["until"] = expired["until"].clone();
    fs::write(dir.join(PAUSE), pause.to_string()).unwrap();
    launch(&host, &dir, "resumed").await;
    // The first job uses one of the twelve slots. Then the mixed listing
    // introduces 2000, which takes precedence over the existing backlog.
    assert_eq!(site.hashes.lock()[3..5], [1013, 2000]);
    assert_eq!(site.hashes.lock().len(), 15);
    launch(&host, &dir, "finished").await;
    launch(&host, &dir, "partial").await;
    assert_eq!(
        *site.listings.lock(),
        ["mixed", "mixed", "mixed", "45", "46"]
    );
    assert_eq!(site.hashes.lock().len(), 18);
    let saved: Value = serde_json::from_slice(&fs::read(checkpoint).unwrap()).unwrap();
    assert_eq!(saved["pending"]["3000"]["category"], "45");
    server.abort();
    fs::remove_dir_all(dir).unwrap();
}
