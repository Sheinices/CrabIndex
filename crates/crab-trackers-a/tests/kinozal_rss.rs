// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! A loopback Kinozal and a separate parser process, with no external requests.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::models::TorrentDetails;
use crab_core::net::cf;
use crab_core::trackers::{login_status, parse_status};
use crab_core::{fdb, net};
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

const SECRET: &str = "session=private-cookie";
const CHILD_PORT: &str = "CRABINDEX_TEST_KINOZAL_RSS_PORT";

#[derive(Default)]
struct Site {
    feed: Mutex<String>,
    status: Mutex<StatusCode>,
    requests: Mutex<Vec<String>>,
    replies: Mutex<HashMap<i32, (StatusCode, String)>>,
    hold_next: AtomicBool,
    started: Notify,
    resume: Notify,
}

impl Site {
    fn publish(&self, host: &str, ids: &[i32], hour: u8) {
        self.publish_categories(host, ids.iter().map(|&id| (id, 8)), hour);
    }

    fn publish_categories(
        &self,
        host: &str,
        items: impl IntoIterator<Item = (i32, i32)>,
        hour: u8,
    ) {
        let mut xml = String::from("<rss version=\"2.0\"><channel>");
        for (id, category) in items {
            let link = format!("{host}/details.php?id={id}");
            xml.push_str(&format!(
                "<item><title>Кино {id} / Movie {id} / 2026 / HD</title>
                <link>{link}</link><category>{category}</category><guid>{link}</guid>
                <pubDate>Sat, 26 Dec 2026 {hour:02}:00:00 +0000</pubDate></item>"
            ));
        }
        xml.push_str("</channel></rss>");
        *self.feed.lock() = xml;
    }

    fn took(&self, expected: &[&str]) {
        assert_eq!(std::mem::take(&mut *self.requests.lock()), expected);
    }
}

async fn rss(State(site): State<Arc<Site>>, headers: HeaderMap) -> Response {
    assert!(!headers.contains_key("authorization"));
    assert!(!headers.contains_key("cookie"));
    assert!(!headers.contains_key("referer"));
    site.requests.lock().push("rss".into());
    let status = *site.status.lock();
    match status {
        StatusCode::FOUND => (status, [("location", "/browse.php")]).into_response(),
        StatusCode::TOO_MANY_REQUESTS => (status, [("retry-after", "3600")]).into_response(),
        _ => (status, site.feed.lock().clone()).into_response(),
    }
}

async fn details(
    State(site): State<Arc<Site>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let id = params["id"].parse::<i32>().unwrap();
    assert_eq!(params["action"], "2");
    assert_eq!(headers["cookie"], SECRET);
    assert_eq!(headers["x-requested-with"], "XMLHttpRequest");
    assert!(headers["referer"]
        .to_str()
        .unwrap()
        .ends_with(&format!("/details.php?id={id}")));
    assert!(
        pending()[id.to_string()].is_object(),
        "not checkpointed before request"
    );
    site.requests.lock().push(id.to_string());
    if site.hold_next.swap(false, Ordering::SeqCst) {
        site.started.notify_one();
        site.resume.notified().await;
    }
    let (status, text) = site
        .replies
        .lock()
        .get(&id)
        .cloned()
        .unwrap_or_else(|| (StatusCode::OK, format!("{id:040x}")));
    (status, net::cp1251().encode(&text).0.into_owned())
}

async fn browse(State(site): State<Arc<Site>>) -> impl IntoResponse {
    site.requests.lock().push("html".into());
    StatusCode::FORBIDDEN
}

struct PausedBrowser;

#[async_trait::async_trait]
impl cf::ChallengeSolver for PausedBrowser {
    fn retry_at(&self, _: &str) -> Option<DateTime<Utc>> {
        Some(Utc::now() + TimeDelta::minutes(20))
    }

    async fn fetch(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: &[(String, String)],
    ) -> Option<String> {
        panic!("no browser during the pause")
    }
}

fn options(host: &str) -> AppOptions {
    let mut options = AppOptions::default();
    options.Kinozal.host = host.to_owned();
    options.Kinozal.feedUrl = Some(format!("{host}/rss.xml?key=private-feed"));
    options.Kinozal.reqMinute = -1;
    options.Kinozal.cookie = Some(SECRET.into());
    options.flaresolverr.enable = false;
    options.logParsers = false;
    options
}

fn queue_path() -> PathBuf {
    fs::read_dir("Data/temp")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("kinozal_hashQueue-")
        })
        .unwrap()
}

fn pending() -> Value {
    let raw = fs::read_to_string(queue_path()).unwrap();
    for secret in [SECRET, "private-feed", "http://", "magnet:"] {
        assert!(!raw.contains(secret));
    }
    let queue: Value = serde_json::from_str(&raw).unwrap();
    queue["pending"].clone()
}

fn saved(id: i32) -> TorrentDetails {
    let key = fdb::id_index::lookup("kinozal", id).unwrap();
    fdb::read_shard(&fdb::path_db(&key))
        .unwrap()
        .into_values()
        .find(|row| kinozal::url_id(&row.url) == id)
        .unwrap()
}

async fn child_process(port: u16) {
    let host = format!("http://127.0.0.1:{port}");
    let mut config = options(&host);
    if std::env::var("CRABINDEX_TEST_KINOZAL_PHASE").as_deref() == Ok("site-pause") {
        set_current(config);
        assert!(kinozal::parse(0).await.starts_with("paused"));
        assert!(kinozal::parse(1).await.starts_with("paused"));
        assert!(cf::retry_at(&host).unwrap() > Utc::now() + TimeDelta::minutes(59));
        assert_eq!(pending().as_object().unwrap().len(), 3);
        return;
    }
    config.flaresolverr.enable = true;
    config.flaresolverr.url = host;
    set_current(config);
    cf::register_solver(Arc::new(PausedBrowser));
    login_status::report("kinozal", Err(login_status::SITE_VERIFICATION.into()));
    let response = kinozal::parse(0).await;
    assert!(response.starts_with("paused"), "{response}");
    assert!(response.contains("queued=2"));
    assert!(login_status::get("kinozal").unwrap().verification_pending);
    assert_eq!(parse_status::snapshot()["kinozal"].consecutive_failures, 0);
    assert!(fdb::master_db().is_empty());
}

async fn launch_parser(port: u16, phase: &str) {
    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .env(CHILD_PORT, port.to_string())
        .env("CRABINDEX_TEST_KINOZAL_PHASE", phase)
        .args(["--exact", "rss_queue_recovers_after_restart"])
        .output()
        .await
        .unwrap();
    assert!(
        child.status.success(),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

async fn check_revisions(site: &Site, host: &str) {
    let mut row = saved(101);
    assert_eq!(row.name, "Кино 101");
    assert_eq!(row.originalname, "Movie 101");
    assert_eq!(row.types, ["movie"]);
    assert_eq!(row.magnet, format!("magnet:?xt=urn:btih:{:040X}", 101));
    row.sizeName = "2 ГБ".into();
    row.sid = 31;
    row.pir = 7;
    row.magnet.push_str("&dn=keep");
    assert_eq!(fdb::add_or_update_counted(&[row]), 1);

    site.publish(host, &[101], 10);
    assert!(kinozal::parse(0).await.contains("known=1"));
    site.took(&["rss"]);

    site.publish(host, &[101], 11);
    assert!(kinozal::parse(0).await.contains("saved=1"));
    site.took(&["rss", "101"]);
    let row = saved(101);
    assert_eq!((row.sid, row.pir), (31, 7));
    assert_eq!(row.sizeName, "2 ГБ");
    assert!(row.magnet.ends_with("&dn=keep"));
    assert_eq!(row.createTime.to_rfc3339(), "2026-12-26T11:00:00+00:00");

    site.publish(host, &[101], 12);
    site.replies
        .lock()
        .insert(101, (StatusCode::OK, "b".repeat(40)));
    assert!(kinozal::parse(0).await.contains("saved=1"));
    site.took(&["rss", "101"]);
    let changed = saved(101);
    assert!(changed.magnet.ends_with(&"B".repeat(40)));
    assert_eq!((changed.sid, changed.pir, changed.size), (0, 0, 0.0));
    assert!(changed.sizeName.is_empty());

    site.publish(host, &[101], 10);
    assert!(kinozal::parse(0).await.contains("known=1"));
    site.took(&["rss"]);
    assert_eq!(saved(101).magnet, changed.magnet);
}

async fn check_session_changes(site: &Site, host: &str) {
    site.publish(host, &[202], 10);
    let mut anonymous = options(host);
    anonymous.Kinozal.cookie = None;
    set_current(anonymous);
    let missing = kinozal::parse(0).await;
    assert!(missing.contains("credentials not configured"), "{missing}");
    site.took(&["rss"]);
    assert!(pending()["202"].is_object());

    set_current(options(host));
    site.hold_next.store(true, Ordering::SeqCst);
    let parse = tokio::spawn(kinozal::parse(0));
    tokio::time::timeout(std::time::Duration::from_secs(5), site.started.notified())
        .await
        .unwrap();
    assert_eq!(kinozal::parse(0).await, "work");
    let mut changed = options(host);
    changed.Kinozal.cookie = Some("session=changed".into());
    set_current(changed);
    site.resume.notify_one();
    let stale = parse.await.unwrap();
    assert!(stale.contains("settings changed"), "{stale}");
    site.took(&["rss", "202"]);
    assert!(pending()["202"].is_object());
    assert!(fdb::id_index::lookup("kinozal", 202).is_none());

    let mut disabled = options(host);
    disabled.disable_trackers.push("kinozal".into());
    set_current(disabled);
    assert_eq!(kinozal::parse(0).await, "disabled");
    site.took(&[]);
    set_current(options(host));
    assert!(kinozal::parse(0).await.contains("saved=1"));
    site.took(&["rss", "202"]);
}

async fn check_storage_recovery(site: &Site, host: &str) {
    // Block only FileDB's temporary destination, leaving queue writes intact.
    site.publish(host, &[201], 10);
    let key = fdb::key_db("Кино 201", "Movie 201");
    let tmp = format!("{}.tmp", fdb::path_db(&key));
    fs::create_dir(&tmp).unwrap();
    let failed = kinozal::parse(0).await;
    assert!(failed.contains("FileDB write failed"), "{failed}");
    site.took(&["rss", "201"]);
    assert!(pending()["201"].is_object());
    fs::remove_dir(&tmp).unwrap();

    // A cached copy from the failed shard write must not acknowledge the job.
    // If only the master index fails next, the shard is already durable.
    let master_tmp = "Data/masterDb.bz.tmp";
    fs::create_dir(master_tmp).unwrap();
    let failed = kinozal::parse(0).await;
    assert!(failed.contains("could not save FileDB index"), "{failed}");
    site.took(&["rss", "201"]);
    assert!(pending()["201"].is_object());
    assert_eq!(saved(201).title, "Кино 201 / Movie 201 / 2026 / HD");
    fs::remove_dir(master_tmp).unwrap();

    // Replay the unacknowledged queue after the item has left the feed.
    site.publish(host, &[101], 12);
    let recovered = kinozal::parse(0).await;
    assert!(recovered.contains("cached=1"), "{recovered}");
    site.took(&["rss"]);
    assert!(pending().as_object().unwrap().is_empty());
    assert!(!fdb::is_master_db_dirty());
}

async fn check_missing_and_refusals(site: &Site, host: &str) {
    site.publish(host, &[104, 105], 12);
    site.replies
        .lock()
        .insert(105, (StatusCode::NOT_FOUND, "a".repeat(40)));
    let result = kinozal::parse(0).await;
    assert!(result.contains("missingHash=1"), "{result}");
    site.took(&["rss", "105", "104"]);
    assert!(fdb::id_index::lookup("kinozal", 105).is_none());
    assert_eq!(pending()["105"]["failures"], 1);
    kinozal::parse(0).await;
    site.took(&["rss"]);

    site.publish(host, &[105, 106], 13);
    site.replies
        .lock()
        .insert(106, (StatusCode::FORBIDDEN, "refused".into()));
    site.replies.lock().remove(&105);
    assert!(kinozal::parse(0).await.contains("HTTP 403"));
    site.took(&["rss", "106"]);
    assert_eq!(pending().as_object().unwrap().len(), 2);

    *site.status.lock() = StatusCode::FOUND;
    assert!(kinozal::parse(0).await.contains("HTTP 302"));
    site.took(&["rss"]);
    *site.status.lock() = StatusCode::OK;
    *site.feed.lock() = "<html>Just a moment</html>".into();
    assert!(kinozal::parse(0).await.contains("refused"));
    site.took(&["rss"]);

    site.replies.lock().clear();
    *site.feed.lock() = "<rss><channel><item>".into();
    assert!(kinozal::parse(0).await.contains("saved=2"));
    site.took(&["rss", "106", "105"]);
    assert_eq!(parse_status::snapshot()["kinozal"].consecutive_failures, 3);

    let path = queue_path();
    let checkpoint = fs::read(&path).unwrap();
    fs::write(&path, "broken").unwrap();
    assert!(kinozal::parse(0).await.contains("invalid RSS hash queue"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "broken");
    site.took(&[]);
    fs::write(path, checkpoint).unwrap();
}

async fn check_full_feed(site: &Site, host: &str) {
    let supported = (1001..=1096).map(|id| (id, 8));
    let other = [(1097, 3), (1098, 4), (1099, 48), (1100, 3)];
    site.publish_categories(host, supported.chain(other), 14);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("{host}/cron/kinozal/parse");
    let mut processed = BTreeSet::new();
    for turn in 1..=8 {
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let summary = response.text().await.unwrap();
        assert!(
            summary.contains("items=96 skipped=4 invalid=0"),
            "{summary}"
        );
        assert!(summary.contains("saved=12 "), "{summary}");
        let requests = std::mem::take(&mut *site.requests.lock());
        assert_eq!(requests.len(), 13);
        assert_eq!(requests[0], "rss");
        for id in &requests[1..] {
            let id = id.parse::<i32>().unwrap();
            assert!(processed.insert(id), "duplicate hash request for {id}");
        }
        assert_eq!(pending().as_object().unwrap().len(), 96 - 12 * turn);
    }
    assert_eq!(processed, (1001..=1096).collect());
    assert!(kinozal::parse(0).await.contains("known=96 queued=0"));
    site.took(&["rss"]);
}

async fn check_limits(site: &Site, host: &str) {
    site.publish(host, &[107, 108], 14);
    site.replies.lock().insert(
        108,
        (
            StatusCode::OK,
            "Вам доступно к просмотру лишь 100 раздач в сутки".into(),
        ),
    );
    assert!(kinozal::parse(0).await.contains("kind=daily-limit"));
    site.took(&["rss", "108"]);
    site.publish(host, &[109], 15);
    let response = kinozal::parse(0).await;
    assert!(response.starts_with("paused"), "{response}");
    site.took(&["rss"]);
    assert_eq!(pending().as_object().unwrap().len(), 3);

    *site.status.lock() = StatusCode::TOO_MANY_REQUESTS;
    assert!(kinozal::parse(0).await.contains("HTTP 429"));
    site.took(&["rss"]);
    assert!(cf::retry_at(host).unwrap() > Utc::now() + TimeDelta::minutes(59));
    assert!(kinozal::parse(0).await.starts_with("paused"));
    assert!(kinozal::parse(1).await.starts_with("paused"));
    site.took(&[]);
    assert_eq!(pending().as_object().unwrap().len(), 3);
}

#[tokio::test]
async fn rss_queue_recovers_after_restart() {
    if let Ok(port) = std::env::var(CHILD_PORT) {
        child_process(port.parse().unwrap()).await;
        return;
    }
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("kinozal-rss-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let site = Arc::new(Site::default());
    let app = Router::new()
        .route("/rss.xml", get(rss))
        .route("/get_srv_details.php", get(details))
        .route("/browse.php", get(browse))
        .with_state(site.clone())
        .merge(kinozal::router());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host = format!("http://{address}");
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    site.publish(&host, &[101, 102, 102], 10);
    launch_parser(address.port(), "browser-pause").await;
    site.took(&["rss"]);
    assert_eq!(pending().as_object().unwrap().len(), 2);

    set_current(options(&host));
    site.publish(&host, &[103], 11);
    let response = kinozal::parse(0).await;
    assert!(response.contains("saved=3"), "{response}");
    site.took(&["rss", "103", "102", "101"]);
    assert!(pending().as_object().unwrap().is_empty());
    assert!(fs::metadata("Data/masterDb.bz").unwrap().len() > 0);
    check_revisions(&site, &host).await;
    check_storage_recovery(&site, &host).await;
    check_session_changes(&site, &host).await;
    check_missing_and_refusals(&site, &host).await;
    check_full_feed(&site, &host).await;

    let mut config = options(&host);
    config.Kinozal.feedUrl = Some(String::new());
    set_current(config);
    assert!(kinozal::parse(0).await.contains("browse refused"));
    set_current(options(&host));
    assert!(kinozal::parse(1).await.contains("browse refused"));
    *site.status.lock() = StatusCode::NOT_FOUND;
    assert!(kinozal::parse(0).await.contains("browse refused"));
    site.took(&["html", "html", "rss", "html"]);
    *site.status.lock() = StatusCode::OK;
    check_limits(&site, &host).await;
    let pause = fs::read_to_string("Data/temp/kinozal-site-pause.json").unwrap();
    assert!(!pause.contains(SECRET) && !pause.contains("private-feed"));
    launch_parser(address.port(), "site-pause").await;
    site.took(&[]);

    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
