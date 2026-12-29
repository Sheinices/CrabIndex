// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::extract::Query;
use axum::http::{header::RETRY_AFTER, StatusCode};
use axum::response::IntoResponse;
use axum::{routing::get, Router};
use chrono::{DateTime, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::models::{TaskMap, TaskParse};
use crab_core::net::cf;
use crab_core::trackers::{self, cycle, parse_status};
use crab_core::{fdb, time};
use crab_trackers_b::rutracker;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TRACKER: &str = "rutracker";
const MAGNET: &str = "magnet:?xt=urn:btih:00112233445566778899aabbccddeeff00112233";
const LISTING: &str = r#"<div class="torTopic"><a id="tt-42" href="viewtopic.php?t=42">Сериал / Series / Сезон: 1 (Director) [2026, WEB-DL]</a>
<p>2026-11-02 13:45</p><span class="seedmed"><b>9</b></span><span class="leechmed"><b>4</b></span><a class="dl-stub">9 GB</a></div>"#;
const EMPTY_CELL: &str = r#"<tr><td><div class="torTopic">
    <span class="tor-icon tor-approved">√</span>
    <a id="tt-5054836" href="viewtopic.php?t=5054836">Old match [2015, HDTV]</a>
    </div></td><td class="vf-col-tor tCenter med nowrap">
    </td><td class="vf-col-last-post"><p>2015-11-02 13:45</p></td></tr>"#;
const FEED: &str = r#"<feed xmlns="http://www.w3.org/2005/Atom"><id>tag:rto.feed,2000:/f/842</id>
<entry><id>tag:rto.feed,2026-12-01:/t/42</id><updated>2026-12-01T08:30:00Z</updated>
<title>[Обновлено] Сериал / Series / Сезон: 1 (Director) [2026, WEB-DL]</title>
<link rel="enclosure" href="magnet:?xt=urn:btih:00112233445566778899AABBCCDDEEFF00112233&amp;dn=Series"/></entry></feed>"#;

#[derive(Default)]
struct Source {
    paused: AtomicBool,
    long_pause: AtomicBool,
    pause_next_listing: AtomicBool,
    listings: Mutex<Vec<String>>,
    topics_ready: AtomicBool,
    topic_reads: AtomicUsize,
    limit_topic: AtomicBool,
    feed_reads: AtomicUsize,
    limit_feed: AtomicBool,
    feed_override: Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl cf::ChallengeSolver for Source {
    fn retry_at(&self, _: &str) -> Option<DateTime<Utc>> {
        self.paused.load(SeqCst).then(|| {
            if self.long_pause.load(SeqCst) {
                Utc::now() + chrono::Duration::hours(2)
            } else {
                Utc::now() + chrono::Duration::milliseconds(100)
            }
        })
    }

    async fn fetch(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: &[(String, String)],
    ) -> Option<String> {
        None
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

async fn wait_for_archive() {
    tokio::time::timeout(Duration::from_secs(8), async {
        while trackers::get_active_jobs()
            .iter()
            .any(|j| j.tracker == TRACKER)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn slots() -> TaskMap {
    trackers::read_json_file(&cycle::task_parse_path_for_tracker(TRACKER)).unwrap()
}

#[tokio::test]
async fn archive_retries_unconfirmed_pages_and_hourly_feed_runs_during_a_host_pause() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-rutracker-queue-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let source = Arc::new(Source::default());
    cf::register_solver(source.clone());
    let app = Router::new()
        .route(
            "/forum/viewforum.php",
            get({
                let source = source.clone();
                move |Query(query): Query<HashMap<String, String>>| async move {
                    let cat = query.get("f").cloned().unwrap_or_default();
                    source.listings.lock().unwrap().push(cat.clone());
                    if source.pause_next_listing.swap(false, SeqCst) {
                        source.paused.store(true, SeqCst);
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if cat == "842" {
                        let listing = format!("{EMPTY_CELL}{LISTING}");
                        if source.limit_topic.load(SeqCst) {
                            return listing.replace("9 GB", "12 GB").into_response();
                        }
                        listing.into_response()
                    } else {
                        EMPTY_CELL.into_response()
                    }
                }
            }),
        )
        .route(
            "/forum/viewtopic.php",
            get({
                let source = source.clone();
                move || async move {
                    source.topic_reads.fetch_add(1, SeqCst);
                    if source.limit_topic.load(SeqCst) {
                        return (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "1")])
                            .into_response();
                    }
                    if source.topics_ready.load(SeqCst) {
                        format!(r#"<a href="{MAGNET}" class="magnet-link">download</a>"#)
                            .into_response()
                    } else {
                        "unavailable".into_response()
                    }
                }
            }),
        )
        .route(
            "/atom/f/842.atom",
            get({
                let source = source.clone();
                move || async move {
                    source.feed_reads.fetch_add(1, SeqCst);
                    if source.limit_feed.load(SeqCst) {
                        (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "120")]).into_response()
                    } else {
                        source
                            .feed_override
                            .lock()
                            .unwrap()
                            .as_deref()
                            .unwrap_or(FEED)
                            .to_owned()
                            .into_response()
                    }
                }
            }),
        );
    let upstream = serve(app).await;
    let mut options = AppOptions::default();
    options.Rutracker.alias = Some(upstream.clone());
    options.Rutracker.feedUrl = Some(format!("{upstream}/atom/f"));
    options.Rutracker.reqMinute = -1;
    options.Rutracker.topicFetchAttempts = 5;
    options.logParsers = false;
    set_current(options);

    // Both successes and skipped slots in 1.4.5 have today's date and the old cycle ID.
    let old = cycle::create_cycle("legacy", 2);
    let mut legacy = TaskMap::new();
    for cat in ["842", "1950"] {
        let mut slot = TaskParse::new(0);
        cycle::mark_done_in_cycle(&mut slot, &old);
        legacy.insert(cat.into(), vec![slot]);
    }
    cycle::write_json_atomic(&cycle::task_parse_path_for_tracker(TRACKER), &legacy).unwrap();
    cycle::save_state(&cycle::cycle_path_for_tracker(TRACKER), &old);
    assert!(cycle::has_pending_work(TRACKER));
    for failures in 1..=4 {
        rutracker::parse_all_task(Some("842".into()), 1);
        wait_for_archive().await;
        let (active, pending, _) = cycle::read_cycle_progress(TRACKER);
        let active = active.unwrap();
        assert_ne!(active.CycleId, old.CycleId);
        assert_eq!(pending, 2);
        let slot = &slots()["842"][0];
        assert!(cycle::is_pending_in_cycle(slot, &active));
        assert_eq!(slot.parseAllFailCount, failures);
        assert_eq!(source.topic_reads.load(SeqCst), failures as usize);
    }

    // In a bounded run the healthy forum gets its turn ahead of the failed page.
    rutracker::parse_all_task(None, 1);
    wait_for_archive().await;
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 1);
    // Both the mixed listing and the page of old posts must skip empty cells.
    assert_eq!(source.topic_reads.load(SeqCst), 4);
    assert_eq!(slots()["1950"][0].parseAllFailCount, 0);
    let before = source.listings.lock().unwrap().len();
    let failures = parse_status::snapshot()[TRACKER].consecutive_failures;
    source.paused.store(true, SeqCst);
    let api = serve(rutracker::router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let hourly = format!("{api}/cron/rutracker/parse?cat=842");
    let latest = format!("{api}/cron/rutracker/parselatest?pages=1");
    let path = cycle::task_parse_path_for_tracker(TRACKER);
    let queue = std::fs::read(&path).unwrap();
    assert_eq!(client.get(latest).send().await.unwrap().status(), 503);
    assert_eq!(
        parse_status::snapshot()[TRACKER].consecutive_failures,
        failures
    );
    assert_eq!(rutracker::parse_all_task(None, 0), "paused");
    assert_eq!(rutracker::update_tasks_parse(None), "paused");
    assert!(trackers::get_active_jobs().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), queue);
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    assert_eq!(source.listings.lock().unwrap().len(), before);
    assert_eq!(slots()["842"][0].parseAllFailCount, 4);
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 1);

    source.topics_ready.store(true, SeqCst);
    source.paused.store(false, SeqCst);
    assert_eq!(rutracker::parse_all_task(None, 0), "ok");
    wait_for_archive().await;
    assert_eq!(source.listings.lock().unwrap().len(), before + 1);
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 0);
    assert_eq!(slots()["842"][0].parseAllFailCount, 0);

    // A feed replay must preserve the richer HTML metadata and the canonical magnet.
    let key = &fdb::master_db_snapshot()[0].0;
    let url = "https://rutracker.org/forum/viewtopic.php?t=42";
    let row = &fdb::open_read(key, false, false)[url];
    assert_eq!(
        (row.sid, row.pir, row.sizeName.as_str(), row.magnet.as_str()),
        (9, 4, "9 GB", MAGNET)
    );
    let updated = row.updateTime;
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    let replay = &fdb::open_read(key, false, false)[url];
    assert_eq!((replay.sid, replay.pir, replay.updateTime), (9, 4, updated));
    assert_eq!(replay.createTime, row.createTime);
    assert!(!time::is_min(&replay.createTime));
    assert_eq!(replay.magnet, MAGNET);

    // The archive has already recorded this ID even though the startup scan is
    // still pending. Atom must move it exactly once and keep its metadata.
    assert!(!fdb::id_index::is_ready());
    source.paused.store(true, SeqCst);
    *source.feed_override.lock().unwrap() =
        Some(FEED.replace("Сериал / Series", "Новое / Renamed"));
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    let cold_key = fdb::key_db("Новое", "Renamed");
    let cold = &fdb::open_read(&cold_key, false, false)[url];
    assert_eq!((cold.sid, cold.pir, cold.size), (9, 4, 9_663_676_416.0));
    assert!(!fdb::master_db().contains_key(key));
    assert_eq!(fdb::master_db().len(), 1);
    *source.feed_override.lock().unwrap() = None;
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    assert!(!fdb::master_db().contains_key(&cold_key));

    // Do not acknowledge a rename or delete the old copy when the destination cannot be saved.
    assert!(fdb::id_index::build().1.is_empty());
    let new_key = fdb::key_for_torrent("Другое", "Changed");
    let destination = fdb::open_write(&new_key).unwrap();
    let path = fdb::path_for_key(&new_key);
    std::fs::create_dir_all(&path).unwrap();
    let renamed_feed = FEED.replace("Сериал / Series", "Другое / Changed");
    *source.feed_override.lock().unwrap() = Some(renamed_feed.clone());
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 502);
    assert!(fdb::open_read(key, false, false).contains_key(url));
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    drop(destination);
    assert!(!fdb::open_read(key, false, false).contains_key(url));
    let renamed = &fdb::read_shard(&path).unwrap()[url];
    assert_eq!(
        (renamed.sid, renamed.pir, renamed.sizeName.as_str()),
        (9, 4, "9 GB")
    );

    // A changed BTIH must invalidate the old size in the same bucket and
    // across a rename, even when HTML is not available for a fresh listing.
    let replacement =
        renamed_feed.replace("00112233445566778899AABBCCDDEEFF00112233", &"b".repeat(40));
    *source.feed_override.lock().unwrap() = Some(replacement);
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    let changed = &fdb::open_read(&new_key, false, false)[url];
    assert_eq!((changed.sid, changed.pir, changed.size), (0, 0, 0.0));
    assert!(changed.sizeName.is_empty());
    assert!(changed.magnet.contains(&"b".repeat(40)));

    *source.feed_override.lock().unwrap() = None;
    assert_eq!(client.get(&hourly).send().await.unwrap().status(), 200);
    let reverted = &fdb::open_read(key, false, false)[url];
    assert_eq!((reverted.sid, reverted.pir, reverted.size), (0, 0, 0.0));
    assert!(!fdb::master_db().contains_key(&new_key));
    source.paused.store(false, SeqCst);

    let feed_reads = source.feed_reads.load(SeqCst);
    source.limit_feed.store(true, SeqCst);
    for _ in 0..2 {
        assert_eq!(client.get(&hourly).send().await.unwrap().status(), 503);
    }
    assert_eq!(source.feed_reads.load(SeqCst), feed_reads + 1);

    // A host pause on one page must leave the other forum a turn after the pause.
    let start = source.listings.lock().unwrap().len();
    source.pause_next_listing.store(true, SeqCst);
    rutracker::parse_all_task(None, 0);
    tokio::time::timeout(Duration::from_secs(8), async {
        while !trackers::get_active_jobs()
            .iter()
            .any(|job| job.tracker == TRACKER && job.current_category.is_some())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(source.paused.load(SeqCst));
    assert_eq!(source.listings.lock().unwrap().len(), start + 1);
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 2);
    let first = source.listings.lock().unwrap()[start].clone();
    assert!(slots()[&first][0].parseAllDeferredAt.is_some());
    assert_eq!(slots()[&first][0].parseAllFailCount, 0);

    source.paused.store(false, SeqCst);
    wait_for_archive().await;
    {
        let listings = source.listings.lock().unwrap();
        let order = &listings[start..];
        assert_eq!(order.len(), 3);
        assert_ne!(order[0], order[1]);
        assert_eq!(order[0], order[2]);
    }
    assert!(slots()[&first][0].parseAllDeferredAt.is_none());
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 0);

    // A long pause releases the worker. Resume the same cycle with the
    // deferred page at the tail, without retrying the source while paused.
    let start = source.listings.lock().unwrap().len();
    source.long_pause.store(true, SeqCst);
    source.pause_next_listing.store(true, SeqCst);
    assert_eq!(rutracker::parse_all_task(None, 0), "ok");
    wait_for_archive().await;
    let (cycle, pending, _) = cycle::read_cycle_progress(TRACKER);
    let cycle_id = cycle.unwrap().CycleId;
    assert_eq!(pending, 2);
    assert!(source.paused.load(SeqCst));
    assert_eq!(rutracker::parse_all_task(None, 0), "paused");
    assert_eq!(source.listings.lock().unwrap().len(), start + 1);
    let first = source.listings.lock().unwrap()[start].clone();
    assert!(slots()[&first][0].parseAllDeferredAt.is_some());
    assert_eq!(slots()[&first][0].parseAllFailCount, 0);

    source.paused.store(false, SeqCst);
    source.long_pause.store(false, SeqCst);
    assert_eq!(rutracker::parse_all_task(None, 0), "ok");
    wait_for_archive().await;
    let (cycle, pending, _) = cycle::read_cycle_progress(TRACKER);
    assert_eq!(cycle.unwrap().CycleId, cycle_id);
    assert_eq!(pending, 0);
    {
        let listings = source.listings.lock().unwrap();
        assert_eq!(listings.len(), start + 3);
        assert_ne!(listings[start + 1], first);
        assert_eq!(listings[start + 2], first);
    }

    // A changed topic that returns 429 twice cannot trap the entire worker.
    // The failed revision must not replace the stored magnet or size.
    let before = source.topic_reads.load(SeqCst);
    source.limit_topic.store(true, SeqCst);
    rutracker::parse_all_task(None, 0);
    wait_for_archive().await;
    assert_eq!(source.topic_reads.load(SeqCst), before + 2);
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 1);
    assert_eq!(slots()["842"][0].parseAllFailCount, 0);
    assert!(slots()["842"][0].parseAllDeferredAt.is_some());
    assert_eq!(fdb::open_read(key, false, false)[url].sizeName, "9 GB");

    source.limit_topic.store(false, SeqCst);
    let until = cf::retry_at(&upstream).unwrap();
    assert_eq!(rutracker::parse_all_task(None, 0), "paused");
    assert!(trackers::get_active_jobs().is_empty());
    let wait = (until - Utc::now()).to_std().unwrap_or_default();
    tokio::time::sleep(wait + Duration::from_millis(10)).await;
    assert_eq!(rutracker::parse_all_task(None, 0), "ok");
    wait_for_archive().await;
    assert_eq!(source.topic_reads.load(SeqCst), before + 2);
    assert!(slots()["842"][0].parseAllDeferredAt.is_none());
    assert_eq!(cycle::read_cycle_progress(TRACKER).1, 0);

    // The solver can fail before its timeout streak reaches the pause
    // threshold. The listing itself was never read in that case.
    let before = parse_status::snapshot()[TRACKER].consecutive_failures;
    cf::mark_guarded("127.0.0.1");
    let log = rutracker::parse(1, Some("842".to_owned()), 1).await;
    assert!(log.contains("deferred until"), "{log}");
    assert_eq!(
        parse_status::snapshot()[TRACKER].consecutive_failures,
        before
    );

    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
