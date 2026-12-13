// SPDX-License-Identifier: AGPL-3.0-or-later

//! Exercise real cron handlers against loopback sources. Config, task files and
//! the active job registry are process-wide, so each test holds the same guard.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::Query;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::{routing::get, Router};
use crab_core::config::{set_current, AppOptions, TRACKER_SLUGS};
use crab_core::models::{TaskMap, TaskParse};
use crab_core::trackers::{self, cycle, login_status, parse_status};
use tokio::sync::{Mutex, Notify};
use tower::ServiceExt;

static LOCK: Mutex<()> = Mutex::const_new(());

struct TestDir {
    original: std::path::PathBuf,
    path: std::path::PathBuf,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl TestDir {
    async fn enter() -> Self {
        let guard = LOCK.lock().await;
        let original = std::env::current_dir().unwrap();
        let path = std::env::temp_dir().join(format!("crab-jobs-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        std::env::set_current_dir(&path).unwrap();
        crab_core::ensure_data_dirs();
        set_current(AppOptions::default());
        Self {
            original,
            path,
            _guard: guard,
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.original).unwrap();
        std::fs::remove_dir_all(&self.path).unwrap();
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn cron(app: &Router, path: &str) -> (u16, String) {
    let request = Request::get(format!("/cron/{path}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn wait_for_jobs() {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !trackers::get_active_jobs().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn disabled_cron_and_resume_leave_queues_intact_and_clear_old_alerts() {
    let _dir = TestDir::enter().await;
    let app = crab_trackers_a::router()
        .merge(crab_trackers_b::router())
        .merge(crab_trackers_c::router())
        .merge(crab_trackers_d::router())
        .merge(crab_trackers_e::router());
    let path = cycle::task_parse_path_for_tracker("toloka");
    let mut tasks = TaskMap::new();
    tasks.insert("96".into(), vec![TaskParse::new(1)]);
    cycle::write_json_atomic(&path, &tasks).unwrap();
    cycle::save_state(
        &cycle::cycle_path_for_tracker("toloka"),
        &cycle::create_cycle("test", 1),
    );
    let before = std::fs::read(&path).unwrap();

    parse_status::record("megapeer", false);
    parse_status::record("other", true);
    login_status::report("toloka", Err("old login error".into()));
    static JOB: trackers::WorkFlag = trackers::WorkFlag::new();
    let stopped = Arc::new(Notify::new());
    let signal = stopped.clone();
    trackers::run_parse_all_task_in_background("toloka", &JOB, move |ct| async move {
        ct.cancelled().await;
        signal.notify_one();
        Ok(())
    });
    let mut config = AppOptions::default();
    config.disable_trackers = TRACKER_SLUGS
        .iter()
        .map(|name| name.to_uppercase())
        .collect();
    set_current(config.clone());
    trackers::apply_tracker_config(&config);
    tokio::time::timeout(Duration::from_secs(2), stopped.notified())
        .await
        .unwrap();
    wait_for_jobs().await;
    for tracker in TRACKER_SLUGS {
        let path = format!("{tracker}/parse");
        assert_eq!(
            cron(&app, &path).await,
            (200, "disabled".to_owned()),
            "{path}"
        );
    }
    for path in [
        "toloka/updatetasksparse",
        "toloka/parselatest",
        "toloka/parsealltask",
        "kinozal/updatetasksparse",
        "kinozal/parsealltask",
        "kinozal/parselatest",
        "knaben/backfill",
        "subsplease/parseshows",
        "bitru/backfill",
        "bitru/parsefromdate",
        "lostfilm/parsepages",
        "lostfilm/parseseasonpacks",
    ] {
        assert_eq!(
            cron(&app, path).await,
            (200, "disabled".to_owned()),
            "{path}"
        );
    }
    let resume = crab_ops::maintenance::resume::resume_with(vec![Arc::new(
        crab_trackers_b::toloka::Starter,
    )])
    .await;
    assert_eq!(resume["jobs"][0]["result"], "disabled");
    assert_eq!(resume["jobs"][0]["pending"], 1);
    assert_eq!(resume["jobs"][0]["disabled"], true);
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert!(trackers::get_active_jobs().is_empty());
    parse_status::record("megapeer", false);
    set_current(AppOptions::default());
    assert!(login_status::get("toloka").is_none());
    assert!(!parse_status::snapshot().contains_key("megapeer"));
    let saved: serde_json::Value =
        trackers::read_json_file("Data/temp/parser-status.json").unwrap();
    assert!(saved.get("megapeer").is_none());
    assert!(saved.get("other").is_some());
}

#[tokio::test]
async fn portal_limit_skips_only_the_remaining_category_in_this_cycle() {
    let _dir = TestDir::enter().await;
    let visited = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let source = Router::new()
        .route(
            "/forum/portal.php",
            get({
                let visited = visited.clone();
                let entered = entered.clone();
                let resume = resume.clone();
                move |Query(q): Query<HashMap<String, String>>| {
                    let visited = visited.clone();
                    let entered = entered.clone();
                    let resume = resume.clone();
                    async move {
                        let key = format!("{}/{}", q["c"], q["start"]);
                        let mut visits = visited.lock().await;
                        visits.push(key.clone());
                        let first_pass = visits.len() == 3;
                        drop(visits);
                        match key.as_str() {
                            "4/0" => "<title>Sign in :: NNM-Club</title>".into_response(),
                            "4/25" => Redirect::temporary("/forum/viewtopic.php?t=1626984")
                                .into_response(),
                            _ => {
                                if first_pass {
                                    entered.notify_one();
                                    resume.notified().await;
                                }
                                "<title>NNM-Club</title><div class='paginport'></div>"
                                    .into_response()
                            }
                        }
                    }
                }
            }),
        )
        .route(
            "/forum/viewtopic.php",
            get(|| async { "<title>FAQ :: NNM-Club</title>" }),
        );
    let mut config = AppOptions::default();
    config.NNMClub.host = serve(source).await;
    config.NNMClub.reqMinute = -1;
    set_current(config);
    let path = cycle::task_parse_path_for_tracker("nnmclub");
    let mut tasks = TaskMap::new();
    tasks.insert("4".into(), [3, 0, 1, 2].map(TaskParse::new).into());
    tasks.insert("7".into(), vec![TaskParse::new(0)]);
    cycle::write_json_atomic(&path, &tasks).unwrap();

    assert_eq!(crab_trackers_a::nnmclub::parse_all_task(), "ok");
    tokio::time::timeout(Duration::from_secs(4), entered.notified())
        .await
        .unwrap();
    let job = trackers::get_active_jobs().pop().unwrap();
    assert_eq!(job.pages_completed, 4);
    let status = serde_json::to_value(crab_ops::maintenance::resume::describe("nnmclub")).unwrap();
    assert_eq!(status["pagesSkipped"], 3);
    assert_eq!(status["pagesFailed"], 1);
    assert_eq!(status["pagesSucceeded"], 0);
    assert_eq!(
        job.page_results,
        Some(trackers::PageCounts {
            succeeded: 0,
            skipped: 3,
            failed: 1
        })
    );
    resume.notify_one();
    wait_for_jobs().await;
    assert_eq!(*visited.lock().await, ["4/0", "4/25", "7/0"]);
    let (_, pending, total) = cycle::read_cycle_progress("nnmclub");
    assert_eq!((pending, total), (1, 5));
    let saved: TaskMap = trackers::read_json_file(&path).unwrap();
    assert_eq!(saved["4"][1].parseAllFailCount, 1);
    assert_eq!(saved["4"].len(), 4);
    visited.lock().await.clear();
    resume.notify_one();
    crab_trackers_a::nnmclub::parse_latest(4).await;
    assert_eq!(*visited.lock().await, ["4/0", "4/25", "7/0"]);
}

fn windows_1251(body: &str) -> Vec<u8> {
    crab_core::net::cp1251().encode(body).0.into_owned()
}

#[tokio::test]
async fn kinozal_keeps_missing_hash_pending_then_reuses_only_verified_magnets() {
    let _dir = TestDir::enter().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let visited = Arc::new(Mutex::new(Vec::new()));
    let source = Router::new()
        .route(
            "/browse.php",
            get({
                let visited = visited.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    if q.contains_key("d") {
                        visited.lock().await.push(q["c"].clone());
                    }
                    if q["c"] != "8" {
                        return windows_1251(
                            "<title>Кинозал</title><a>Выход</a>Нет активных раздач",
                        );
                    }
                    windows_1251(
                        r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">
                        <tr class="bg"><td class="nam"><a href="/details.php?id=4123" class="r0">Тест / Test / 2026 / HD</a></td>
                        <td class="s">1 ГБ</td><td class="sl_s">18</td>
                        <td class="sl_p">1</td><td class="s">01.02.2026 в 10:30</td></tr></table>"#,
                    )
                }
            }),
        )
        .route(
            "/get_srv_details.php",
            get({
                let calls = calls.clone();
                move |headers: HeaderMap| async move {
                    assert!(headers["referer"].to_str().unwrap().ends_with("/details.php?id=4123"));
                    match calls.fetch_add(1, SeqCst) {
                        0 | 2 => windows_1251("Торрент файл не найден."),
                        1 => windows_1251("Доступ запрещён"),
                        _ => windows_1251(&format!("<li>Инфо хэш: <b>{}</b></li>", "A".repeat(40))),
                    }
                }
            }),
        );
    let mut config = AppOptions::default();
    config.Kinozal.host = serve(source).await;
    config.Kinozal.cookie = Some("session=test".into());
    config.Kinozal.reqMinute = -1;
    set_current(config);

    let api = crab_trackers_a::kinozal::router();
    let mut tasks = crab_core::models::NestedTaskMap::new();
    for cat in ["8", "6"] {
        tasks
            .entry(cat.into())
            .or_default()
            .insert("&d=2026&t=1".into(), vec![TaskParse::new(1)]);
    }
    let path = cycle::task_parse_path_for_tracker("kinozal");
    cycle::write_json_atomic(&path, &tasks).unwrap();

    let (status, log) = cron(&api, "kinozal/parse?page=1").await;
    assert_eq!(status, 502);
    assert!(log.contains("8 - 1 / False"));
    assert_eq!(parse_status::snapshot()["kinozal"].consecutive_failures, 0);
    assert_eq!(cron(&api, "kinozal/parsealltask").await.0, 200);
    wait_for_jobs().await;
    let saved: crab_core::models::NestedTaskMap = trackers::read_json_file(&path).unwrap();
    let slot = &saved["8"]["&d=2026&t=1"][0];
    assert!(slot.parseAllDeferredAt.is_some());
    assert_eq!(slot.parseAllFailCount, 0);
    assert_eq!(cycle::read_cycle_progress("kinozal").1, 2);
    assert_eq!(cron(&api, "kinozal/parsealltask").await.0, 200);
    wait_for_jobs().await;
    assert_eq!(*visited.lock().await, ["8", "6", "8"]);
    assert_eq!(cycle::read_cycle_progress("kinozal").1, 1);
    assert_eq!(cron(&api, "kinozal/parselatest?pages=1").await.0, 200);
    assert_eq!(cycle::read_cycle_progress("kinozal").1, 0);
    assert_eq!(cron(&api, "kinozal/parselatest?pages=1").await.0, 200);
    assert_eq!(calls.load(SeqCst), 4);
}

#[tokio::test]
async fn kinozal_stops_repeated_unknown_replies_and_recovers_from_release_controls() {
    let _dir = TestDir::enter().await;
    let mode = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let details = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/browse.php",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q["c"] != "8" {
                    return windows_1251("<title>Кинозал</title><a>Выход</a>Нет активных раздач");
                }
                let mut html = String::from(
                    r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">"#,
                );
                for id in 8101..=8105 {
                    html.push_str(&format!(
                        r#"<tr class="bg"><td class="nam">
                        <a href="/details.php?id={id}" class="r0">Релиз {id} / Release / 2026 / HD</a></td>
                        <td class="s">1 ГБ</td><td class="sl_s">18</td>
                        <td class="sl_p">1</td><td class="s">01.02.2026 в 10:30</td></tr>"#
                    ));
                }
                html.push_str("</table>");
                windows_1251(&html)
            }),
        )
        .route(
            "/get_srv_details.php",
            get({
                let calls = calls.clone();
                let mode = mode.clone();
                move |headers: HeaderMap| async move {
                    assert_eq!(headers["x-requested-with"], "XMLHttpRequest");
                    calls.fetch_add(1, SeqCst);
                    if mode.load(SeqCst) == 1 {
                        return windows_1251("Доступ запрещён");
                    }
                    format!("{:117}", "private-token").into_bytes()
                }
            }),
        )
        .route(
            "/details.php",
            get({
                let details = details.clone();
                let mode = mode.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    details.fetch_add(1, SeqCst);
                    let id = if mode.load(SeqCst) == 2 { &q["id"] } else { "1" };
                    windows_1251(&format!(
                        r#"<a>Выход</a><a href="/download.php?id={id}" data-infohash="{}">download</a>"#,
                        "A".repeat(40)
                    ))
                }
            }),
        );
    let mut config = AppOptions::default();
    config.Kinozal.host = serve(source).await;
    config.Kinozal.cookie = Some("session=test".into());
    config.Kinozal.reqMinute = -1;
    set_current(config);

    let api = crab_trackers_a::kinozal::router();
    let path = "kinozal/parse?page=1";
    let (status, log) = cron(&api, path).await;
    assert_eq!(status, 503);
    assert!(log.contains("repeated=3"));
    assert!(log.contains("bytes=117 kind=unknown"));
    assert!(!log.contains("private-token"));
    assert_eq!(calls.load(SeqCst), 3);
    assert_eq!(details.load(SeqCst), 3);

    mode.store(1, SeqCst);
    assert_eq!(cron(&api, path).await.0, 503);
    assert_eq!(calls.load(SeqCst), 4);
    assert_eq!(details.load(SeqCst), 3);

    mode.store(2, SeqCst);
    assert_eq!(cron(&api, path).await.0, 200);
    assert_eq!(cron(&api, path).await.0, 200);
    assert_eq!(calls.load(SeqCst), 9);
    assert_eq!(details.load(SeqCst), 8);
}

const TORRENT: &[u8] = b"d4:infod6:lengthi12e4:name4:testee";

#[tokio::test]
async fn anistar_uses_the_right_episode_link_and_stops_on_a_refused_download() {
    let _dir = TestDir::enter().await;
    let downloads = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/:category/",
            get(|| async { r#"<a href="/123-show.html">Show</a>"# }),
        )
        .route(
            "/123-show.html",
            get(|| async {
                windows_1251(&format!(
                    r#"<h1>Тестовый сериал / Example</h1>
            <div class="torrent" id="torrent_10_info">
                <a href="/engine/gettorrent.php?id=10&amp;type=file">download</a>
                <div class="info_d1">Серия 1</div></div>
            <div id="torrent_11_info" class="torrent">
                <a href="magnet:?xt=urn:btih:{}">magnet</a>
                <div class="info_d1">Серия 2</div></div>"#,
                    "B".repeat(40)
                ))
            }),
        )
        .route(
            "/engine/gettorrent.php",
            get({
                let downloads = downloads.clone();
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let count = downloads.fetch_add(1, SeqCst);
                    async move {
                        assert!(headers["referer"]
                            .to_str()
                            .unwrap()
                            .ends_with("/123-show.html"));
                        assert_eq!(q["id"], "10");
                        assert_eq!(q["type"], "file");
                        if count == 0 {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        TORRENT.into_response()
                    }
                }
            }),
        );
    let mut config = AppOptions::default();
    config.Anistar.alias = Some(serve(source).await);
    config.Anistar.reqMinute = -1;
    set_current(config);
    let api = crab_trackers_c::anistar::router();
    let path = "anistar/parse?limit_page=1";
    assert_eq!(cron(&api, path).await, (503, "partial".into()));
    assert_eq!(downloads.load(SeqCst), 1);
    assert!(parse_status::snapshot()["anistar"].consecutive_failures > 0);
    assert_eq!(cron(&api, path).await, (200, "ok".into()));
    assert_eq!(downloads.load(SeqCst), 2);
    assert_eq!(parse_status::snapshot()["anistar"].consecutive_failures, 0);
}

#[tokio::test]
async fn viruseproject_reports_denial_empty_partial_and_recovery() {
    let _dir = TestDir::enter().await;
    let mode = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route("/releases/:slug", get({
            let mode = mode.clone();
            let reads = reads.clone();
            move |uri: axum::http::Uri| {
                reads.fetch_add(1, SeqCst);
                let current = mode.load(SeqCst);
                async move {
                    if current == 0 {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    if current == 1 || (current == 2 && uri.path().ends_with("movies")) {
                        return "<div class='itemListView'></div>".into_response();
                    }
                    r#"<h3 class='recent catItemTitle'><a title='one' href='/releases/serials/test'>one</a></h3>"#.into_response()
                }
            }
        }))
        .route("/releases/serials/test", get(|| async {
            r#"<h2 class='itemTitle'>Сериал / Series / 2026</h2>
            <a href='/releases/serials/download/7_abcd' title='one.720p.torrent'>720p (1 GB)</a>"#
        }))
        .route("/releases/serials/download/7_abcd", get(|| async { TORRENT }));
    let mut config = AppOptions::default();
    config.Viruseproject.alias = Some(serve(source).await);
    set_current(config);
    let api = crab_trackers_d::viruseproject::router();
    let path = "viruseproject/parse?limit_page=1";
    assert_eq!(cron(&api, path).await, (503, "unavailable".into()));
    assert_eq!(reads.load(SeqCst), 1);
    mode.store(1, SeqCst);
    assert_eq!(cron(&api, path).await, (502, "empty".into()));
    assert!(parse_status::snapshot()["viruseproject"].consecutive_failures >= 5);
    mode.store(2, SeqCst);
    assert_eq!(cron(&api, path).await, (502, "partial".into()));
    mode.store(3, SeqCst);
    assert_eq!(cron(&api, path).await, (200, "ok".into()));
    assert_eq!(
        parse_status::snapshot()["viruseproject"].consecutive_failures,
        0
    );
}

#[tokio::test]
async fn retry_budget_is_a_skip_and_confirmed_only_slots_stay_pending() {
    use trackers::PageOutcome::{Failed, Skipped, Succeeded};

    let _dir = TestDir::enter().await;
    let mut slot = TaskParse::new(1);
    let mut state = cycle::create_cycle("test", 1);
    for _ in 1..cycle::DEFAULT_FAIL_BUDGET {
        assert_eq!(
            cycle::note_attempt("kinozal", &mut slot, &state, false),
            Failed
        );
        assert!(cycle::is_pending_in_cycle(&slot, &state));
    }
    assert_eq!(
        cycle::note_attempt("kinozal", &mut slot, &state, false),
        Skipped
    );
    assert!(!cycle::is_pending_in_cycle(&slot, &state));

    state = cycle::create_cycle("test", 1);
    state.ConfirmedPagesOnly = true;
    for _ in 0..=cycle::DEFAULT_FAIL_BUDGET {
        assert_eq!(
            cycle::note_attempt("rutracker", &mut slot, &state, false),
            Failed
        );
        assert!(cycle::is_pending_in_cycle(&slot, &state));
    }
    assert_eq!(
        cycle::note_attempt("rutracker", &mut slot, &state, true),
        Succeeded
    );
    assert_eq!(slot.parseAllFailCount, 0);
}

#[tokio::test]
async fn broken_torrent_responses_do_not_generate_hundreds_of_downloads() {
    let _dir = TestDir::enter().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/:category/",
            get(|| async { r#"<a href="/927-title.html">show</a>"# }),
        )
        .route(
            "/927-title.html",
            get(|| async {
                let mut html = "<h1>Show</h1>".to_owned();
                for id in 1..=12 {
                    html.push_str(&format!(
                        r#"<div id="torrent_{id}_info" class="torrent"></div>"#
                    ));
                }
                html
            }),
        )
        .route(
            "/engine/gettorrent.php",
            get({
                let attempts = attempts.clone();
                move || {
                    attempts.fetch_add(1, SeqCst);
                    async { "<html>service temporarily unavailable</html>" }
                }
            }),
        );
    let mut config = AppOptions::default();
    config.Anistar.alias = Some(serve(source).await);
    config.Anistar.reqMinute = -1;
    set_current(config);

    let api = crab_trackers_c::anistar::router();
    let result = cron(&api, "anistar/parse?limit_page=1").await;
    assert_eq!(result, (503, "unavailable".into()));
    assert_eq!(attempts.load(SeqCst), 3);
}
