// SPDX-License-Identifier: AGPL-3.0-or-later

//! Replay a day after a prolonged 429 streak with a loopback site and FileDB.
//! Only the fixture's clock and its temporary queue deadlines move forward.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::trackers::{cycle, parse_status, ParseAllStarter};
use crab_core::{fdb, net};
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;

#[derive(Default)]
struct Site {
    turns: Vec<Vec<i32>>,
    refused: bool,
    empty: bool,
}

impl Site {
    fn request(&mut self, id: i32) -> bool {
        // The fixture admits 36 requests in four quarter-hour turns. After
        // a refusal no further HTTP requests are allowed during the test.
        assert!(!self.refused);
        let used: usize = self.turns.iter().rev().take(4).map(Vec::len).sum();
        self.turns.last_mut().unwrap().push(id);
        self.refused = used >= 36;
        !self.refused
    }
}

type Shared = Arc<Mutex<Site>>;

async fn browse(
    State(site): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    assert!(query.is_empty(), "expected a single mixed listing");
    let mut site = site.lock();
    if !site.request(0) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    // Five new IDs per quarter hour. The other rows overlap older listings.
    let start = 1100 + (site.turns.len() - 1) * 5;
    let count = if site.empty { 0 } else { 50 };
    let mut html = String::from(r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">"#);
    for id in start..start + count {
        html.push_str(&format!(
            r#"<tr class="bg"><td><img src="/pic/cat/8.gif"></td>
            <td class="nam"><a href="/details.php?id={id}" class="r0">Кино {id} / Movie {id} / 2026 / HD</a></td>
            <td class="s">2 ГБ</td><td class="sl_s">18</td>
            <td class="sl_p">1</td><td class="s">30.12.2026 в 10:30</td></tr>"#
        ));
    }
    html.push_str("</table>");
    net::cp1251().encode(&html).0.into_owned().into_response()
}

async fn details(
    State(site): State<Shared>,
    Query(query): Query<HashMap<String, i32>>,
) -> Response {
    let id = query["id"];
    if !site.lock().request(id) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    format!("{id:040X}").into_response()
}

fn seed_queue(host: &str) -> String {
    let expired = Utc::now() - TimeDelta::minutes(5);
    cycle::write_json_atomic(
        "Data/temp/kinozal-site-pause.json",
        &json!({
            "origin": host,
            "status": 429,
            "consecutive429": 5,
            "until": expired,
            "freshDone": false,
        }),
    )
    .unwrap();
    let key = cycle::compute_fingerprint(&[host.to_owned()]);
    let path = format!("Data/temp/kinozal_hashQueue-{key}.json");
    let mut queue = json!({ "pending": {}, "listingFirstAfter429": false });
    for id in 1..=56 {
        queue["pending"][id.to_string()] = json!({
            "title": format!("Раздача {id} / 2026 / HD"),
            "category": "8",
            "published": "2026-12-29T10:00:00Z",
            "revision": id <= 44,
            "failures": 0,
            "nextTry": expired - TimeDelta::hours(24) + TimeDelta::seconds(id),
        });
    }
    cycle::write_json_atomic(&path, &queue).unwrap();
    path
}

fn advance(path: &str, elapsed: TimeDelta) {
    let mut queue: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    for field in ["until", "nextTurn", "lastListing"] {
        if let Some(value) = queue["pacing"][field].as_str() {
            let time = value.parse::<DateTime<Utc>>().unwrap();
            queue["pacing"][field] = json!(time - elapsed);
        }
    }
    cycle::write_json_atomic(path, &queue).unwrap();
}

// Simulate a restart after FileDB committed the release but before the
// parser could acknowledge it in the queue.
fn replay_saved_job(path: &str, id: i32) {
    let mut queue: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let mut job = queue["pending"][(id - 1).to_string()].clone();
    job["title"] = json!(format!("Кино {id} / Movie {id} / 2026 / HD"));
    queue["pending"][id.to_string()] = job;
    cycle::write_json_atomic(path, &queue).unwrap();
}

fn verify_requests(turns: &[Vec<i32>]) {
    assert_eq!(turns[0], [56, 0, 1149]);
    assert_eq!(turns[3], [1144, 1, 1143]);
    assert_eq!(turns[8][0], 0);

    // If the cap applies across the whole day instead, only two of the
    // first 36 requests go to discovery and 30 fetch freshly listed IDs.
    let first = turns.iter().flatten().take(36);
    assert_eq!(first.clone().filter(|&&id| id == 0).count(), 2);
    assert_eq!(first.filter(|&&id| id >= 1000).count(), 30);

    let mut saved = HashSet::new();
    for (index, turn) in turns.iter().enumerate() {
        let listing = usize::from(index % 8 == 0);
        let older = usize::from(index % 4 == 3);
        assert_eq!(turn.len(), 2 + listing + older);
        for &id in turn.iter().filter(|&&id| id != 0) {
            assert!(saved.insert(id), "duplicate request for {id}");
            let key = fdb::id_index::lookup("kinozal", id).unwrap();
            let rows = fdb::read_shard(&fdb::path_db(&key)).unwrap();
            let expected = format!("magnet:?xt=urn:btih:{id:040X}");
            assert!(rows.values().any(|row| row.magnet == expected));
        }
    }
    assert_eq!(saved.len(), 216);
    assert_eq!(saved.iter().filter(|&&id| id <= 44).count(), 24);
}

fn paced_fixture(checkpoint: &[u8]) -> Value {
    let mut queue: Value = serde_json::from_slice(checkpoint).unwrap();
    queue["pacing"]["until"] = json!(Utc::now() + TimeDelta::hours(1));
    queue["pacing"]["lastListing"] = Value::Null;
    queue
}

async fn check_empty_listing(site: &Shared, path: &str, checkpoint: &[u8]) {
    let mut queue = paced_fixture(checkpoint);
    queue["pending"] = json!({});
    cycle::write_json_atomic(path, &queue).unwrap();
    site.lock().empty = true;
    for expected in [vec![0], vec![], vec![0]] {
        site.lock().turns.push(Vec::new());
        let response = kinozal::parse(0).await;
        assert!(!response.contains("error"), "{response}");
        assert_eq!(site.lock().turns.last().unwrap(), &expected);
        assert_eq!(kinozal::parse_all_task(), "paused");
        advance(path, TimeDelta::minutes(15));
    }
    site.lock().empty = false;
}

async fn check_full_queue(site: &Shared, path: &str, checkpoint: &[u8]) {
    let mut full = paced_fixture(checkpoint);
    let job = full["pending"]["45"].clone();
    full["pending"] = json!({});
    for id in 10001..=14096 {
        full["pending"][id.to_string()] = job.clone();
    }
    cycle::write_json_atomic(path, &full).unwrap();

    // Eight of the 50 rows were saved by the regular turn. Count only
    // uncached IDs as overflow and still process the queued hashes.
    site.lock().turns.push(Vec::new());
    let response = kinozal::parse(0).await;
    assert!(response.contains("overflow=42 "), "{response}");
    assert!(response.contains("0 - 0 / False"), "{response}");
    assert!(response.contains("saved=2 "), "{response}");
    assert_eq!(site.lock().turns.last().unwrap(), &[0, 14096, 14095]);
    let queue: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let pending = queue["pending"].as_object().unwrap();
    assert_eq!(pending.len(), 4094);
    assert!(pending.contains_key("10001"));
    assert!(!pending.contains_key("14096"));
}

#[tokio::test]
async fn persistent_rate_limits_spread_hashes_and_reuse_recent_listings() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("kinozal-paced-{}", rand::random::<u64>()));
    fs::create_dir_all(dir.join("Data/temp")).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let site = Shared::default();
    let app = Router::new()
        .route("/browse.php", get(browse))
        .route("/get_srv_details.php", get(details))
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let path = seed_queue(&host);
    let mut config = AppOptions::default();
    config.Kinozal.host = host;
    config.Kinozal.reqMinute = -1;
    config.Kinozal.cookie = Some("test-cookie".into());
    config.flaresolverr.enable = false;
    config.logParsers = false;
    set_current(config);

    for turn in 0..96 {
        match turn {
            1 => replay_saved_job(&path, 1149),
            3 => replay_saved_job(&path, 1145),
            _ => {}
        }
        site.lock().turns.push(Vec::new());
        let response = kinozal::parse(0).await;
        assert!(!site.lock().refused, "turn {turn}: {response}");
        let expected = if turn % 4 == 3 { 3 } else { 2 };
        assert!(
            response.contains(&format!("saved={expected} ")),
            "{response}"
        );
        assert!(response.contains("new=2 "), "{response}");
        assert_eq!(
            response.contains("cached=1 "),
            matches!(turn, 1 | 3),
            "{response}"
        );
        assert!(kinozal::parse(0).await.starts_with("paused"));
        assert!(kinozal::Starter.archive_retry_at().is_some());
        assert_eq!(kinozal::update_tasks_parse().await, "paused");
        let status = kinozal::hash_queue_status(&crab_core::conf().Kinozal)
            .unwrap()
            .unwrap();
        assert!(status.retry_at_utc.unwrap() > Utc::now());
        assert_eq!(parse_status::snapshot()["kinozal"].consecutive_failures, 0);
        advance(&path, TimeDelta::minutes(15));
    }

    verify_requests(&site.lock().turns);
    let checkpoint = fs::read(&path).unwrap();
    site.lock().turns.push(Vec::new());
    let regular = kinozal::parse(0).await;
    assert!(regular.contains("saved=12 "), "{regular}");
    assert!(!regular.contains("pacedUntil="), "{regular}");

    check_empty_listing(&site, &path, &checkpoint).await;
    check_full_queue(&site, &path, &checkpoint).await;

    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
