// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::routing::get;
use axum::Router;
use crab_core::config::{set_current, AppOptions};
use crab_core::{fdb, trackers::parse_status};
use crab_trackers_b::rutracker;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test]
async fn cron_reports_failures_then_recovers_and_indexes_a_topic() {
    const LIST: &str = include_str!("fixtures/Rutracker/forum_842.html");
    const TOPIC: &str = r#"<a href="magnet:?xt=urn:btih:00112233445566778899aabbccddeeff00112233" class="magnet-link">download</a>"#;
    let listing_state = Arc::new(AtomicU8::new(0));
    let topics_ready = Arc::new(AtomicBool::new(false));
    let upstream = Router::new()
        .route(
            "/forum/viewforum.php",
            get({
                let state = listing_state.clone();
                move || async move {
                    match state.load(Ordering::Relaxed) {
                        1 => r#"<div class="torTopic">unrecognizable row</div>"#,
                        2 => LIST,
                        3 => "Страница <b>1</b> из <b>1</b>",
                        _ => "unavailable",
                    }
                }
            }),
        )
        .route(
            "/forum/viewtopic.php",
            get({
                let ready = topics_ready.clone();
                move || async move {
                    if ready.load(Ordering::Relaxed) {
                        TOPIC
                    } else {
                        "unavailable"
                    }
                }
            }),
        );
    let mut options = AppOptions::default();
    options.Rutracker.host = serve(upstream).await;
    options.Rutracker.alias = None;
    options.Rutracker.reqMinute = -1;
    options.Rutracker.topicFetchAttempts = 1;
    options.flaresolverr.enable = false;
    options.logParsers = false;
    set_current(options);

    let original = std::env::current_dir().unwrap();
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-rutracker-{now}"));
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let base = serve(rutracker::router()).await;
    let url = format!("{base}/cron/rutracker/parse?cat=842&maxtopics=1");

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for _ in 0..3 {
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 502);
    }
    assert_eq!(
        parse_status::snapshot()["rutracker"].consecutive_failures,
        3
    );

    listing_state.store(1, Ordering::Relaxed);
    assert_eq!(client.get(&url).send().await.unwrap().status(), 502);
    crab_core::trackers::cycle::write_json_atomic(
        "Data/temp/rutracker_taskParse.json",
        &serde_json::json!({"842": [crab_core::models::TaskParse::new(0)]}),
    )
    .unwrap();
    let latest = format!("{base}/cron/rutracker/parselatest?pages=1");
    assert_eq!(client.get(&latest).send().await.unwrap().status(), 502);
    listing_state.store(2, Ordering::Relaxed);
    assert_eq!(client.get(&url).send().await.unwrap().status(), 502);
    assert!(fdb::master_db_snapshot().is_empty());
    topics_ready.store(true, Ordering::Relaxed);
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("842 - 0 - True"));
    let health = &parse_status::snapshot()["rutracker"];
    assert_eq!(health.consecutive_failures, 0);
    assert!(health.last_success.is_some());
    let shards = fdb::master_db_snapshot();
    assert_eq!(shards.len(), 1);
    let rows = fdb::read_shard(&fdb::path_for_key(&shards[0].0)).unwrap();
    assert!(rows
        .values()
        .any(|t| t.trackerName == "rutracker" && !t.magnet.is_empty()));
    listing_state.store(3, Ordering::Relaxed);
    assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
    parse_status::flush();
    assert!(dir.join("Data/temp/parser-status.json").is_file());
    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
