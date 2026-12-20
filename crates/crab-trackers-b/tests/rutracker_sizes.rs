// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::extract::{Path, Query, State};
use axum::http::{header::RETRY_AFTER, StatusCode};
use axum::response::IntoResponse;
use axum::{routing::get, Router};
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_trackers_b::rutracker;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::{Arc, Mutex};

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
const QUEUE: &str = "Data/temp/rutracker_sizes.json";

#[derive(Clone, Copy)]
enum Feed {
    Interrupted,
    OneForum,
    Empty,
    ManyForums,
}

struct Fixture {
    feed: Feed,
    listings: usize,
    topics: Vec<i32>,
    limited: bool,
}

type Mock = Arc<Mutex<Fixture>>;

async fn feed(Path(file): Path<String>, State(mock): State<Mock>) -> impl IntoResponse {
    let cat = file.strip_suffix(".atom").unwrap();
    let category = rutracker::categories::get(cat).unwrap();
    let ids = match mock.lock().unwrap().feed {
        Feed::Interrupted if cat == "2004" => return StatusCode::BAD_GATEWAY.into_response(),
        Feed::OneForum | Feed::Interrupted if cat == "259" => 1..28,
        Feed::ManyForums if category.types.contains(&"sport") => {
            let id = 10000 + cat.parse::<i32>().unwrap();
            id..id + 1
        }
        _ => 0..0,
    };
    let mut entries = String::new();
    for id in ids {
        entries.push_str(&format!(
            r#"<entry><id>tag:rto.feed,2026-12-01:/t/{id}</id>
            <title>Match {id} / Highlights [2026, HDTV]</title>
            <updated>2026-12-01T22:00:00Z</updated>
            <link rel="enclosure" href="magnet:?xt=urn:btih:{HASH}"/></entry>"#
        ));
    }
    format!(
        r#"<feed xmlns="http://www.w3.org/2005/Atom">
        <id>tag:rto.feed,2000:/f/{cat}</id>{entries}</feed>"#
    )
    .into_response()
}

async fn listing(State(mock): State<Mock>) -> &'static str {
    mock.lock().unwrap().listings += 1;
    // None of the feed entries is still on the first page.
    r#"<div class="torTopic"><a id="tt-99">Unrelated</a></div>
        <a class="dl-stub">7 GB</a>"#
}

async fn topic(
    Query(q): Query<HashMap<String, i32>>,
    State(mock): State<Mock>,
) -> impl IntoResponse {
    let id = q["t"];
    let mut mock = mock.lock().unwrap();
    mock.topics.push(id);
    if mock.limited {
        return (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "7200")]).into_response();
    }
    let hash = if mock.topics.len() == 1 {
        "a".repeat(40)
    } else {
        HASH.to_owned()
    };
    format!(
        r#"<link rel="canonical" href="viewtopic.php?t={id}">
        <div>Размер: 888 MB</div>
        <span id="tor-size"><b>1,5&nbsp;ГБ</b></span>
        <span id="tor-hash">{hash}</span>"#
    )
    .into_response()
}

fn saved(id: i32) -> TorrentDetails {
    let key = fdb::key_db(&format!("Match {id}"), "");
    let db = fdb::read_shard(&fdb::path_db(&key)).unwrap();
    db[&format!("https://rutracker.org/forum/viewtopic.php?t={id}")].clone()
}

#[tokio::test]
async fn size_retries_survive_feed_rotation_and_reject_a_different_revision() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-size-retries-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    let mock = Arc::new(Mutex::new(Fixture {
        feed: Feed::Interrupted,
        listings: 0,
        topics: Vec::new(),
        limited: false,
    }));
    let app = Router::new()
        .route("/feeds/:file", get(feed))
        .route("/forum/viewforum.php", get(listing))
        .route("/forum/viewtopic.php", get(topic))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = AppOptions::default();
    config.Rutracker.feedUrl = Some(format!("{address}/feeds"));
    config.Rutracker.alias = Some(address);
    config.Rutracker.reqMinute = -1;
    config.logParsers = false;
    config.flaresolverr.enable = false;
    set_current(config);

    // The section after 259 fails. All 27 IDs should already be queued,
    // without hitting the HTML server while Atom is unavailable.
    let interrupted = rutracker::parse(0, None, 0).await;
    assert!(interrupted.ends_with("2004 - 0 - False\n"));
    let queue: serde_json::Value = serde_json::from_slice(&fs::read(QUEUE).unwrap()).unwrap();
    assert_eq!(queue["items"].as_object().unwrap().len(), 27);
    {
        let mut state = mock.lock().unwrap();
        assert_eq!((state.listings, state.topics.len()), (0, 0));
        state.feed = Feed::OneForum;
    }

    for (run, expected) in [8, 16, 24, 27].into_iter().enumerate() {
        let log = rutracker::parse(0, None, 0).await;
        assert_eq!(log.lines().count(), 242);
        assert!(log.lines().all(|line| line.ends_with("True")));
        let requested = mock.lock().unwrap().topics.clone();
        assert_eq!(requested.len(), expected);
        assert_eq!(requested.iter().collect::<HashSet<_>>().len(), expected);
        assert_eq!(saved(requested[0]).size, 0.0);
        if run == 0 {
            mock.lock().unwrap().feed = Feed::Empty;
            let before = fs::read_to_string(QUEUE).unwrap();
            assert!(!before.contains("http"));
            assert!(!before.contains("magnet"));
            rutracker::parse(0, Some("259".into()), 0).await;
            assert_eq!(fs::read_to_string(QUEUE).unwrap(), before);
            assert_eq!(mock.lock().unwrap().topics.len(), expected);
        }
    }

    // Only the mismatching revision remains. Make its next retry due.
    let mut queue: serde_json::Value = serde_json::from_slice(&fs::read(QUEUE).unwrap()).unwrap();
    let pending = queue["items"].as_object_mut().unwrap();
    assert_eq!(pending.len(), 1);
    let id = mock.lock().unwrap().topics[0];
    let ticket = pending.get_mut(&id.to_string()).unwrap();
    assert_eq!(ticket["attempts"], 1);
    ticket["after"] = "2000-01-01T00:00:00Z".into();
    fs::write(QUEUE, serde_json::to_vec(&queue).unwrap()).unwrap();
    rutracker::parse(0, None, 0).await;
    assert_eq!(mock.lock().unwrap().topics.last(), Some(&id));
    assert_eq!(fdb::master_db().len(), 27);
    for id in 1..=27 {
        let row = saved(id);
        assert_eq!(row.size, 1_610_612_736.0);
        assert!(row.magnet.ends_with(HASH));
    }
    let queue: serde_json::Value = serde_json::from_slice(&fs::read(QUEUE).unwrap()).unwrap();
    assert!(queue["items"].as_object().unwrap().is_empty());

    // An old installation can also have zero sizes for topics the new feed
    // has never seen. Reuse its startup scan, then run with an empty Atom feed.
    let legacy_url = "https://old.example.invalid/forum/viewtopic.php?t=88";
    let mut existing = TorrentDetails::new("rutracker", &["sport"], legacy_url, "Match 88");
    existing.name = existing.title.clone();
    existing.magnet = format!("magnet:?xt=urn:btih:{HASH}");
    existing.sid = 12;
    fdb::add_or_update(&[existing]);
    let mut backfill = rutracker::SizeBackfill::default();
    let (_, duplicates) = fdb::id_index::build_with(|id, row| backfill.observe(id, row));
    assert!(duplicates.is_empty());
    backfill.publish(&duplicates);
    let count = mock.lock().unwrap().topics.len();
    rutracker::parse(0, None, 0).await;
    assert_eq!(mock.lock().unwrap().topics[count..], [88]);
    let key = fdb::key_db("Match 88", "");
    let legacy = &fdb::read_shard(&fdb::path_db(&key)).unwrap()[legacy_url];
    assert_eq!((legacy.size, legacy.sid), (1_610_612_736.0, 12));

    check_budget_and_pause(&mock).await;
    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

async fn check_budget_and_pause(mock: &Mock) {
    {
        let mut state = mock.lock().unwrap();
        state.feed = Feed::ManyForums;
        state.listings = 0;
        state.topics.clear();
    }
    let log = rutracker::parse(0, None, 0).await;
    assert!(log.lines().all(|line| line.ends_with("True")));
    {
        let mut state = mock.lock().unwrap();
        // More than 32 forums need attention. Individual topics share the
        // cap with listings, even when both queues could use more requests.
        assert_eq!((state.listings, state.topics.len()), (24, 8));
        state.feed = Feed::Empty;
        state.limited = true;
    }
    let earliest = Utc::now() + TimeDelta::hours(2);
    rutracker::parse(0, None, 0).await;
    let limited_id = {
        let state = mock.lock().unwrap();
        assert_eq!((state.listings, state.topics.len()), (24, 9));
        state.topics[8]
    };
    let queue: serde_json::Value = serde_json::from_slice(&fs::read(QUEUE).unwrap()).unwrap();
    let ticket = &queue["items"][limited_id.to_string()];
    assert_eq!(ticket["attempts"], 1);
    let retry: DateTime<Utc> = serde_json::from_value(ticket["after"].clone()).unwrap();
    assert!(retry >= earliest);
    // Atom itself remains usable, but the HTML host must stay paused.
    mock.lock().unwrap().feed = Feed::ManyForums;
    let log = rutracker::parse(0, None, 0).await;
    assert_eq!(log.lines().count(), rutracker::categories::MAP.len());
    assert!(log.lines().all(|line| line.ends_with("True")));
    let state = mock.lock().unwrap();
    assert_eq!((state.listings, state.topics.len()), (24, 9));
}
