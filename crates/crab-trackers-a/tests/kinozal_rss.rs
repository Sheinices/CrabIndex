// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! A loopback Kinozal and a separate parser process, with no external requests.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{AppendHeaders, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::models::TorrentDetails;
use crab_core::net::cf;
use crab_core::trackers::{login_status, parse_status, ParseAllStarter};
use crab_core::{fdb, net};
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

const SECRET: &str = "uid=1; pass=private-cookie;";
const LOGIN_FORM: &str = r#"<form action="/takelogin.php">
    <input name="username"><input name="password" type="password"></form>"#;
const CHILD_PORT: &str = "CRABINDEX_TEST_KINOZAL_RSS_PORT";
const PAUSE_FILE: &str = "Data/temp/kinozal-site-pause.json";

#[derive(Default)]
struct Site {
    feed: Mutex<String>,
    status: Mutex<StatusCode>,
    requests: Mutex<Vec<String>>,
    replies: Mutex<HashMap<i32, (StatusCode, String)>>,
    expire_next: AtomicBool,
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

async fn login(State(site): State<Arc<Site>>, headers: HeaderMap) -> impl IntoResponse {
    assert!(!headers.contains_key("cookie"));
    site.requests.lock().push("login".into());
    (
        StatusCode::FOUND,
        AppendHeaders([
            ("location", "/browse.php"),
            ("set-cookie", "uid=1; path=/"),
            ("set-cookie", "pass=private-cookie; path=/"),
        ]),
    )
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
    if site.expire_next.swap(false, Ordering::SeqCst) {
        return (StatusCode::OK, LOGIN_FORM.as_bytes().to_vec());
    }
    let (status, text) = site.replies.lock().get(&id).cloned().unwrap_or_else(|| {
        let files = format!("<ul><li>Список файлов всего 1</li><li>Инфо хеш: {id:040X}</li></ul>");
        (StatusCode::OK, files)
    });
    (status, net::cp1251().encode(&text).0.into_owned())
}

async fn browse(State(site): State<Arc<Site>>) -> impl IntoResponse {
    site.requests.lock().push("html".into());
    StatusCode::FORBIDDEN
}

enum Browser {
    Paused,
    LoginTimeout,
}

#[async_trait::async_trait]
impl cf::ChallengeSolver for Browser {
    fn retry_at(&self, _: &str) -> Option<DateTime<Utc>> {
        matches!(self, Self::Paused).then(|| Utc::now() + TimeDelta::minutes(20))
    }

    async fn login(
        &self,
        _: cf::LoginPage,
        _: &str,
        _: &str,
    ) -> Result<cf::BrowserPost, cf::BrowserError> {
        assert!(matches!(self, Self::LoginTimeout));
        Err(cf::BrowserError::ChallengeTimeout)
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
    for secret in [
        "private-cookie",
        "private-password",
        "private-feed",
        "http://",
        "magnet:",
    ] {
        assert!(!raw.contains(secret));
    }
    let queue: Value = serde_json::from_str(&raw).unwrap();
    queue["pending"].clone()
}

fn queue_status() -> Option<kinozal::HashQueueStatus> {
    kinozal::hash_queue_status(&crab_core::conf().Kinozal).unwrap()
}

async fn run_hash_attempt(host: &str, phase: &str) {
    let before = Utc::now();
    if phase == "hash-idle" {
        let (code, until) = kinozal::last_http_refusal(host).unwrap();
        assert_eq!(code, 429);
        assert!(until < before);
        let previous = serde_json::to_value(queue_status()).unwrap();
        assert!(kinozal::parse(0).await.contains("attempted=0"));
        assert_eq!(serde_json::to_value(queue_status()).unwrap(), previous);
        assert!(kinozal::Starter.archive_retry_at().is_none());
        return;
    }
    let response = kinozal::parse(0).await;
    let status = serde_json::to_value(queue_status()).unwrap();
    let run = &status["lastRun"];
    let public = status.to_string();
    for private in ["private-", "http://", "Movie", "details.php", "magnet:"] {
        assert!(!public.contains(private), "{public}");
    }
    let listings = parse_status::snapshot();
    if phase == "hash-opening-limited" {
        // The opening hash was refused before we could read the feed.
        // Do not invent a successful listing or count a listing failure.
        assert!(!listings.contains_key("kinozal"));
    } else {
        assert_eq!(listings["kinozal"].consecutive_failures, 0);
    }
    if phase == "hash-recovered" {
        assert!(response.contains("saved=1"), "{response}");
        assert_eq!(run["outcome"], "saved");
        assert_eq!(status["pending"], 0);
        assert!(status["retryAtUtc"].is_null());
        assert!(kinozal::last_http_refusal(host).is_none());
        assert!(kinozal::Starter.archive_retry_at().is_none());
        return;
    }
    let (streak, minutes, saved) = match phase {
        "hash-first" => (1, 15, 0),
        "hash-repeat" => (2, 30, 0),
        "hash-opening-limited" => (3, 60, 0),
        // The newest release succeeds before an older request gets 429.
        "hash-partial" => (1, 15, 1),
        _ => panic!("invalid phase"),
    };
    assert!(
        response.contains("details unavailable: HTTP 429"),
        "{response}"
    );
    assert_eq!(status["pending"], 1);
    assert_eq!(status["httpStatus"], 429);
    assert_eq!(status["consecutive429"], streak);
    assert_eq!(run["outcome"], "rateLimited");
    assert_eq!(run["attempted"], 1 + saved);
    assert_eq!(run["saved"], saved);
    assert_eq!(run["lastSuccessUtc"].is_string(), saved > 0);
    let (code, until) = kinozal::last_http_refusal(host).unwrap();
    assert_eq!(code, 429);
    assert!(until >= before + TimeDelta::minutes(minutes));
    assert!(until <= Utc::now() + TimeDelta::minutes(minutes));
    assert_eq!(queue_status().unwrap().retry_at_utc, Some(until));
    assert_eq!(cf::retry_at(host), Some(until));
    assert_eq!(pending()["2001"]["failures"], 0);
    assert!(kinozal::parse(0).await.starts_with("paused"));
    assert_eq!(kinozal::parse_all_task(), "paused");
    assert_eq!(serde_json::to_value(queue_status()).unwrap(), status);
    assert!(kinozal::last_http_refusal("https://another.test").is_none());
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
    let phase = std::env::var("CRABINDEX_TEST_KINOZAL_PHASE").unwrap();
    if phase.starts_with("paced-") {
        set_current(config);
        check_paced_result(&phase).await;
        return;
    }
    if phase.starts_with("hash-") {
        set_current(config);
        run_hash_attempt(&host, &phase).await;
        return;
    }
    if phase.starts_with("opening-") {
        set_current(config);
        check_opening_result(&phase).await;
        return;
    }
    if phase == "ready-backlog" {
        set_current(config.clone());
        let deadline = kinozal::Starter.archive_retry_at().unwrap();
        assert!(deadline > Utc::now() + TimeDelta::minutes(14));
        assert_eq!(kinozal::parse_all_task(), "paused");
        assert_eq!(kinozal::parse_latest(1).await, "paused");
        assert_eq!(kinozal::update_tasks_parse().await, "paused");
        assert_eq!(kinozal::Starter.archive_retry_at(), Some(deadline));

        config.Kinozal.feedUrl = Some(String::new());
        set_current(config);
        // Switching the discovery method does not discard already discovered
        // IDs or extend the existing reservation on this site.
        assert_eq!(kinozal::Starter.archive_retry_at(), Some(deadline));
        assert_eq!(queue_status().unwrap().source, "html");
        set_current(options("https://another.test"));
        assert!(kinozal::Starter.archive_retry_at().is_none());
        assert!(queue_status().is_none());
        return;
    }
    if phase == "site-pause" {
        set_current(config);
        assert!(kinozal::parse(0).await.starts_with("paused"));
        assert!(kinozal::parse(1).await.starts_with("paused"));
        assert!(cf::retry_at(&host).unwrap() > Utc::now() + TimeDelta::minutes(59));
        assert_eq!(pending().as_object().unwrap().len(), 3);
        let status = queue_status().unwrap();
        assert_eq!(status.pending, 3);
        assert_eq!(status.retry_at_utc, cf::retry_at(&host));
        let public = serde_json::to_value(status).unwrap();
        assert_eq!(public["httpStatus"], 429);
        assert_eq!(public["consecutive429"], 1);
        assert_eq!(public["lastRun"]["outcome"], "dailyLimit");
        return;
    }
    config.flaresolverr.enable = true;
    config.flaresolverr.url = host;
    if phase == "login-timeout" {
        config.Kinozal.cookie = None;
        config.Kinozal.login.u = Some("fixture".into());
        config.Kinozal.login.p = Some("private-password".into());
        set_current(config);
        cf::register_solver(Arc::new(Browser::LoginTimeout));
        cf::mark_guarded("127.0.0.1");
        let response = kinozal::parse(0).await;
        assert!(response.contains("auth=password attempted=0"), "{response}");
        assert!(response.contains("site challenge timed out"), "{response}");
        assert!(response.contains("remaining=2"));
        assert!(!response.contains("private-"));
        assert!(login_status::get("kinozal").unwrap().verification_pending);
        assert_eq!(pending()["101"]["failures"], 0);
        assert_eq!(pending()["102"]["failures"], 0);
        let status = queue_status().unwrap();
        assert_eq!(status.pending, 2);
        assert!(status.retry_at_utc.unwrap() > Utc::now() + TimeDelta::minutes(4));
        assert_eq!(parse_status::snapshot()["kinozal"].consecutive_failures, 0);
        return;
    }
    set_current(config);
    cf::register_solver(Arc::new(Browser::Paused));
    // A restart restores the browser deadline but not the previous login status.
    assert!(login_status::get("kinozal").is_none());
    login_status::register_checker("kinozal", kinozal::login_checker());
    let reason = login_status::check("kinozal").await.unwrap().unwrap_err();
    assert!(reason.contains("source paused until"), "{reason}");
    assert!(login_status::get("kinozal").unwrap().verification_pending);
    let response = kinozal::parse(0).await;
    assert!(response.starts_with("paused"), "{response}");
    assert!(response.contains("queued=2"));
    let status = queue_status().unwrap();
    assert_eq!(status.pending, 2);
    assert!(status.retry_at_utc.unwrap() > Utc::now() + TimeDelta::minutes(19));
    let public = serde_json::to_value(status).unwrap();
    assert_eq!(public.as_object().unwrap().len(), 3);
    assert_eq!(public["source"], "rss");
    assert_eq!(public["pending"], 2);
    assert!(public["retryAtUtc"].is_string());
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

async fn check_hash_authentication(site: &Site, host: &str) {
    let mut config = options(host);
    config.Kinozal.login.u = Some("fixture".into());
    config.Kinozal.login.p = Some("private-password".into());
    set_current(config.clone());
    site.publish(host, &[301], 10);
    site.expire_next.store(true, Ordering::SeqCst);
    let rejected = kinozal::parse(0).await;
    assert!(
        rejected.contains("cookie rejected by Kinozal"),
        "{rejected}"
    );
    assert!(rejected.contains("auth=cookie attempted=1"));
    assert!(!rejected.contains("private-"));
    assert_eq!(pending()["301"]["failures"], 0);
    site.took(&["rss", "301"]);

    // Only an operator removing the static cookie enables the password flow.
    config.Kinozal.cookie = None;
    set_current(config);
    assert!(kinozal::parse(0).await.contains("saved=1"));
    site.took(&["rss", "login", "301"]);

    site.publish(host, &[302, 303], 11);
    site.expire_next.store(true, Ordering::SeqCst);
    let renewed = kinozal::parse(0).await;
    assert!(renewed.contains("saved=2"), "{renewed}");
    assert!(renewed.contains("auth=session attempted=2"));
    assert!(login_status::get("kinozal").unwrap().ok);
    assert!(pending().as_object().unwrap().is_empty());
    site.took(&["rss", "303", "login", "303", "302"]);

    site.publish(host, &[304, 305], 12);
    site.replies
        .lock()
        .insert(305, (StatusCode::OK, "<a href='/takelogin.php'>".into()));
    let truncated = kinozal::parse(0).await;
    assert!(truncated.contains("could not verify Kinozal session"));
    site.took(&["rss", "305"]);
    assert_eq!(pending()["305"]["failures"], 0);

    // A sign-in prompt inside a refusal or an authenticated page is ambiguous.
    for body in [
        "Доступ запрещён. Войдите на сайт".into(),
        format!("Слишком много запросов. {LOGIN_FORM}"),
        "<a href='/logout.php'>Выход</a> Требуется авторизация".into(),
    ] {
        site.replies.lock().insert(305, (StatusCode::OK, body));
        let response = kinozal::parse(0).await;
        assert!(response.contains("details unavailable"), "{response}");
        assert_eq!(pending()["305"]["failures"], 0);
        site.took(&["rss", "305"]);
    }

    site.replies
        .lock()
        .insert(305, (StatusCode::OK, "Требуется авторизация".into()));
    let refused = kinozal::parse(0).await;
    assert!(refused.contains("login required"), "{refused}");
    assert!(!login_status::get("kinozal").unwrap().ok);
    assert_eq!(pending()["305"]["failures"], 0);
    assert_eq!(pending()["304"]["failures"], 0);
    site.took(&["rss", "305", "login", "305"]);

    site.replies
        .lock()
        .insert(305, (StatusCode::FORBIDDEN, String::new()));
    let denied = kinozal::parse(0).await;
    assert!(denied.contains("HTTP 403"), "{denied}");
    site.took(&["rss", "login", "305"]);
    assert_eq!(pending()["305"]["failures"], 0);
    site.replies.lock().remove(&305);
    assert!(kinozal::parse(0).await.contains("saved=2"));
    site.took(&["rss", "305", "304"]);
    set_current(options(host));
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
    let status = queue_status().unwrap();
    assert_eq!(status.pending, 1);
    assert!(status.retry_at_utc.unwrap() > Utc::now() + TimeDelta::minutes(14));
    let run = serde_json::to_value(status).unwrap()["lastRun"].clone();
    assert_eq!(run["outcome"], "missing");
    assert_eq!(run["attempted"], 2);
    assert_eq!(run["saved"], 1);
    assert!(kinozal::Starter.archive_retry_at().is_none());
    kinozal::parse(0).await;
    site.took(&["rss"]);
    assert_eq!(
        serde_json::to_value(queue_status()).unwrap()["lastRun"],
        run
    );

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
    assert!(kinozal::hash_queue_status(&crab_core::conf().Kinozal).is_err());
    assert!(kinozal::parse(0)
        .await
        .contains("invalid Kinozal hash queue"));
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
            format!("Вам доступно к просмотру лишь 100 раздач в сутки. {LOGIN_FORM}"),
        ),
    );
    assert!(kinozal::parse(0).await.contains("kind=daily-limit"));
    site.took(&["rss", "108"]);
    let status = queue_status().unwrap();
    assert_eq!(status.pending, 2);
    assert_eq!(
        status.retry_at_utc,
        Some(kinozal::last_quota(host).unwrap().until)
    );
    let status = serde_json::to_value(status).unwrap();
    assert_eq!(status["dailyLimit"], 100);
    assert_eq!(status["lastRun"]["outcome"], "dailyLimit");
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

fn expire_site_pause() {
    let mut pause: Value = serde_json::from_slice(&fs::read(PAUSE_FILE).unwrap()).unwrap();
    assert_eq!(pause["status"], 429);
    pause["until"] = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339().into();
    fs::write(PAUSE_FILE, serde_json::to_vec(&pause).unwrap()).unwrap();
}

async fn check_hash_backoff(site: &Site, host: &str, port: u16) {
    // Use a clean queue. Only the clock in the loopback fixture advances.
    let previous = std::env::current_dir().unwrap();
    fs::create_dir("backoff").unwrap();
    std::env::set_current_dir("backoff").unwrap();
    *site.status.lock() = StatusCode::OK;
    site.publish(host, &[2001], 14);
    site.replies.lock().insert(
        2001,
        (StatusCode::TOO_MANY_REQUESTS, "private-response".into()),
    );
    launch_parser(port, "hash-first").await;
    site.took(&["rss", "2001"]);
    for phase in [
        "hash-repeat",
        "hash-opening-limited",
        "hash-partial",
        "hash-recovered",
    ] {
        expire_site_pause();
        if phase == "hash-repeat" {
            // A successful public feed with only deferred jobs must not
            // reset the authenticated rate limit or overwrite the last run.
            let path = queue_path();
            let ready = fs::read(&path).unwrap();
            let mut deferred: Value = serde_json::from_slice(&ready).unwrap();
            deferred["pending"]["2001"]["nextTry"] =
                (Utc::now() + TimeDelta::hours(1)).to_rfc3339().into();
            fs::write(&path, serde_json::to_vec(&deferred).unwrap()).unwrap();
            launch_parser(port, "hash-idle").await;
            site.took(&["rss"]);
            fs::write(path, ready).unwrap();
        } else if phase == "hash-partial" {
            site.publish(host, &[2002], 15);
        } else if phase == "hash-recovered" {
            site.replies.lock().clear();
            site.publish(host, &[2001], 14);
        }
        launch_parser(port, phase).await;
        match phase {
            "hash-opening-limited" => site.took(&["2001"]),
            "hash-partial" => site.took(&["rss", "2002", "2001"]),
            "hash-recovered" => site.took(&["2001", "rss"]),
            _ => site.took(&["rss", "2001"]),
        }
    }
    std::env::set_current_dir(previous).unwrap();
}

async fn check_opening_result(phase: &str) {
    let response = kinozal::parse(0).await;
    let status = serde_json::to_value(queue_status()).unwrap();
    let run = &status["lastRun"];
    match phase {
        "opening-seed" => {
            assert!(response.contains("HTTP 429"), "{response}");
            assert_eq!(status["pending"], 2);
            assert_eq!(run["saved"], 0);
        }
        "opening-feed-limited" => {
            assert!(response.contains("HTTP 429"), "{response}");
            assert!(response.contains("attempted=1 saved=1"), "{response}");
            assert_eq!(status["httpStatus"], 429);
            assert_eq!(status["consecutive429"], 1);
            assert_eq!(status["pending"], 1);
            assert_eq!(run["attempted"], 1);
            assert_eq!(run["saved"], 1);
            assert_eq!(run["outcome"], "saved");
            assert!(run["lastSuccessUtc"].is_string());
            assert_eq!(
                saved(3012).magnet,
                format!("magnet:?xt=urn:btih:{:040X}", 3012)
            );
            assert!(pending()["3012"].is_null());
            assert!(pending()["3011"].is_object());
            assert!(kinozal::parse(0).await.starts_with("paused"));
        }
        "opening-resume" => {
            assert!(response.contains("saved=2"), "{response}");
            assert_eq!(status["pending"], 0);
            assert_eq!(run["attempted"], 2);
        }
        _ => panic!("invalid opening phase"),
    }
}

async fn check_opening_checkpoint(site: &Site, host: &str, port: u16) {
    let previous = std::env::current_dir().unwrap();
    fs::create_dir("opening").unwrap();
    std::env::set_current_dir("opening").unwrap();
    site.publish(host, &[3011, 3012], 14);
    site.replies
        .lock()
        .insert(3012, (StatusCode::TOO_MANY_REQUESTS, String::new()));
    launch_parser(port, "opening-seed").await;
    site.took(&["rss", "3012"]);

    expire_site_pause();
    site.replies.lock().clear();
    *site.status.lock() = StatusCode::TOO_MANY_REQUESTS;
    launch_parser(port, "opening-feed-limited").await;
    site.took(&["3012", "rss"]);

    // A confirmed hash reset the HTTP streak. The next turn must still
    // read the feed first, even after restarting the process.
    expire_site_pause();
    *site.status.lock() = StatusCode::OK;
    site.publish(host, &[3013], 15);
    launch_parser(port, "opening-resume").await;
    site.took(&["rss", "3013", "3011"]);
    std::env::set_current_dir(previous).unwrap();
}

async fn check_paced_result(phase: &str) {
    let response = kinozal::parse(0).await;
    let status = serde_json::to_value(queue_status()).unwrap();
    let run = &status["lastRun"];
    assert!(status["retryAtUtc"].is_string());
    assert_eq!(kinozal::parse_all_task(), "paused");
    match phase {
        "paced-paused" => {
            assert!(response.starts_with("paused"), "{response}");
            assert_eq!(status["pending"], 4);
        }
        "paced-limited" => {
            assert!(response.contains("HTTP 429"), "{response}");
            assert_eq!(status["pending"], 4);
            assert_eq!(status["consecutive429"], 1);
            assert_eq!(run["outcome"], "rateLimited");
            assert_eq!(run["attempted"], 1);
            assert_eq!(pending()["5014"]["failures"], 0);
        }
        "paced-start" | "paced-resume" => {
            assert!(response.contains("saved=2 "), "{response}");
            assert!(response.contains("pacedUntil="), "{response}");
            assert_eq!(
                status["pending"],
                if phase == "paced-start" { 4 } else { 3 }
            );
            assert_eq!(run["attempted"], 2);
            assert_eq!(run["outcome"], "saved");
            assert!(status["httpStatus"].is_null());
            return;
        }
        _ => unreachable!(),
    }
    assert!(!parse_status::snapshot().contains_key("kinozal"));
}

fn expire_paced_turn() {
    let path = queue_path();
    let mut queue: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    queue["pacing"]["nextTurn"] = json!(Utc::now() - TimeDelta::minutes(1));
    fs::write(path, serde_json::to_vec(&queue).unwrap()).unwrap();
}

async fn check_paced_restarts(site: &Site, host: &str, port: u16) {
    let previous = std::env::current_dir().unwrap();
    fs::create_dir_all("paced/Data/temp").unwrap();
    std::env::set_current_dir("paced").unwrap();
    let expired = json!({
        "origin": host,
        "status": 429,
        "consecutive429": 4,
        "until": Utc::now() - TimeDelta::minutes(1),
    });
    fs::write(PAUSE_FILE, expired.to_string()).unwrap();
    site.publish(host, &[5011, 5012, 5013, 5014, 5015, 5016], 14);
    launch_parser(port, "paced-start").await;
    site.took(&["rss", "5016", "5015"]);
    let checkpoint = fs::read(queue_path()).unwrap();
    launch_parser(port, "paced-paused").await;
    site.took(&[]);
    assert_eq!(fs::read(queue_path()).unwrap(), checkpoint);

    // Reuse the listing, then respect a new refusal even after a restart.
    expire_paced_turn();
    site.replies
        .lock()
        .insert(5014, (StatusCode::TOO_MANY_REQUESTS, String::new()));
    launch_parser(port, "paced-limited").await;
    site.took(&["5014"]);
    expire_paced_turn();
    launch_parser(port, "paced-paused").await;
    site.took(&[]);

    // Recovery refreshes discovery even when the previous listing was
    // recent. The opening hash still shares the two-request budget.
    expire_site_pause();
    site.replies.lock().clear();
    site.publish(host, &[5013, 5020], 14);
    launch_parser(port, "paced-resume").await;
    site.took(&["5014", "rss", "5020"]);
    std::env::set_current_dir(previous).unwrap();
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
        .route("/takelogin.php", post(login))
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
    launch_parser(address.port(), "ready-backlog").await;
    site.took(&[]);
    launch_parser(address.port(), "login-timeout").await;
    site.took(&["rss"]);

    set_current(options(&host));
    site.publish(&host, &[103], 11);
    let response = kinozal::parse(0).await;
    assert!(response.contains("saved=3"), "{response}");
    assert!(login_status::get("kinozal").unwrap().ok);
    site.took(&["rss", "103", "102", "101"]);
    assert!(pending().as_object().unwrap().is_empty());
    let status = serde_json::to_value(queue_status()).unwrap();
    assert_eq!(status["pending"], 0);
    assert_eq!(status["lastRun"]["outcome"], "saved");
    assert_eq!(status["lastRun"]["saved"], 3);
    assert!(status["lastRun"]["lastSuccessUtc"].is_string());
    assert!(fs::metadata("Data/masterDb.bz").unwrap().len() > 0);
    check_revisions(&site, &host).await;
    check_storage_recovery(&site, &host).await;
    check_session_changes(&site, &host).await;
    check_hash_authentication(&site, &host).await;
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
    let pause = fs::read_to_string(PAUSE_FILE).unwrap();
    assert!(!pause.contains(SECRET) && !pause.contains("private-feed"));
    launch_parser(address.port(), "site-pause").await;
    site.took(&[]);
    check_hash_backoff(&site, &host, address.port()).await;
    check_opening_checkpoint(&site, &host, address.port()).await;
    check_paced_restarts(&site, &host, address.port()).await;

    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
