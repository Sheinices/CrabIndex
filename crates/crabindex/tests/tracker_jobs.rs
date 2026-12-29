// SPDX-License-Identifier: AGPL-3.0-or-later

//! Exercise real cron handlers against loopback sources. Config, task files and
//! the active job registry are process-wide, so each test holds the same guard.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::Router;
use crab_core::config::{set_current, AppOptions, TRACKER_SLUGS};
use crab_core::models::{TaskMap, TaskParse};
use crab_core::parsing::release::{last_refusal, Stage};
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
async fn changing_the_tracker_address_never_reuses_a_cookie_from_another_site() {
    let _dir = TestDir::enter().await;
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut config = AppOptions::default();
    for id in ["first", "second"] {
        let sender = send.clone();
        let site = Router::new()
            .route(
                "/takelogin.php",
                post(move || async move {
                    let mut headers = HeaderMap::new();
                    for cookie in ["PHPSESSID=test", "uid=1", &format!("pass={id}")] {
                        headers.append("set-cookie", cookie.parse().unwrap());
                    }
                    headers
                }),
            )
            .route(
                "/browse.php",
                get(move |headers: HeaderMap| async move {
                    sender.send(headers.get("cookie").cloned()).unwrap();
                    r#"<div id="navtop"></div>"#
                }),
            );
        config.Baibako.host = serve(site).await;
        config.Baibako.login.u = Some("fixture".into());
        config.Baibako.login.p = Some("fixture-password".into());
        set_current(config.clone());

        assert_eq!(crab_trackers_c::baibako::parse(0, 0).await, "ok");
        let cookie = received.try_recv().unwrap().unwrap();
        assert_eq!(
            cookie.to_str().unwrap(),
            format!("PHPSESSID=test; uid=1; pass={id}")
        );
    }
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
    trackers::run_parse_all_task_in_background(
        &crab_trackers_b::toloka::Starter,
        &JOB,
        move |ct| async move {
            ct.cancelled().await;
            signal.notify_one();
            Ok(())
        },
    );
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
async fn kinozal_reports_real_refusals_but_skips_a_known_pause_without_a_request() {
    let _dir = TestDir::enter().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let source = Router::new().route(
        "/browse.php",
        get({
            let calls = calls.clone();
            move || async move {
                if calls.fetch_add(1, SeqCst) == 0 {
                    return StatusCode::FORBIDDEN.into_response();
                }
                (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")]).into_response()
            }
        }),
    );
    let mut config = AppOptions::default();
    config.Kinozal.host = serve(source).await;
    config.Kinozal.reqMinute = -1;
    config.Kinozal.cookie = Some("session=test".into());
    config.flaresolverr.enable = false;
    set_current(config);

    let api = crab_trackers_a::kinozal::router();
    let path = "kinozal/parse";
    let (status, body) = cron(&api, path).await;
    assert_eq!(status, 503);
    assert!(body.contains("refused HTTP 403"), "{body}");
    let (status, body) = cron(&api, path).await;
    assert_eq!(status, 503);
    assert!(body.contains("HTTP 429"), "{body}");
    let failures = parse_status::snapshot()["kinozal"].consecutive_failures;
    let (status, body) = cron(&api, path).await;
    assert_eq!(status, 200);
    assert!(body.starts_with("paused (source paused until"), "{body}");
    assert_eq!(
        parse_status::snapshot()["kinozal"].consecutive_failures,
        failures
    );
    assert_eq!(calls.load(SeqCst), 2);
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
    assert!(log.contains("control=no-matching-download"));
    assert!(log.contains("shape=text visible=13 markers=none"));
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

#[tokio::test]
async fn kinozal_uses_quota_for_new_ids_first_and_pauses_all_detail_jobs() {
    let _dir = TestDir::enter().await;
    let phase = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let browsed = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/browse.php",
            get({
                let phase = phase.clone();
                let browsed = browsed.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    browsed.fetch_add(1, SeqCst);
                    let update = phase.load(SeqCst) != 0;
                    let (id, day, size) = match q["c"].as_str() {
                        "8" => (7100, 3, if update { 2 } else { 1 }),
                        "6" if update => (7110, 1, 1),
                        "15" if update => (7120, 2, 1),
                        _ => {
                            return windows_1251(
                                "<title>Кинозал</title><a>Выход</a>Нет активных раздач",
                            );
                        }
                    };
                    windows_1251(&format!(
                        r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">
                        <tr class="bg"><td class="nam">
                        <a href="/details.php?id={id}" class="r0">Фильм {id} / Release {id} / 2026 / HD</a></td>
                        <td class="s">{size} ГБ</td><td class="sl_s">18</td>
                        <td class="sl_p">1</td><td class="s">0{day}.02.2026 в 10:30</td></tr></table>"#
                    ))
                }
            }),
        )
        .route(
            "/get_srv_details.php",
            get({
                let calls = calls.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    let id = q["id"].parse::<i32>().unwrap();
                    calls.lock().await.push(id);
                    if id == 7110 {
                        return windows_1251(
                            "private-account. Вам доступно к просмотру лишь 100 раздач в сутки.",
                        );
                    }
                    windows_1251(&format!("Инфо хеш: {id:040x}"))
                }
            }),
        );
    let mut config = AppOptions::default();
    let host = serve(source).await;
    config.Kinozal.host = host.clone();
    config.Kinozal.cookie = Some("session=test".into());
    config.Kinozal.reqMinute = -1;
    set_current(config);

    let api = crab_trackers_a::kinozal::router();
    let path = "kinozal/parse?page=1";
    assert_eq!(cron(&api, path).await.0, 200);
    phase.store(1, SeqCst);
    let (status, log) = cron(&api, path).await;
    assert_eq!(status, 503);
    assert!(log.contains("kind=daily-limit limit=100"));
    assert!(!log.contains("private-account"));
    assert!(log.contains("15 - 1\n"));
    assert!(log.contains("8 - 1 / False"));
    assert_eq!(*calls.lock().await, [7100, 7120, 7110]);
    assert_eq!(parse_status::snapshot()["kinozal"].consecutive_failures, 0);

    let pause = std::fs::read_to_string("Data/temp/kinozal-quota.json").unwrap();
    assert!(!pause.contains("private-account"));
    assert!(!pause.contains("session=test"));
    assert!(crab_trackers_a::kinozal::last_quota(&host).is_some());
    assert!(crab_trackers_a::kinozal::last_quota("https://example.org").is_none());
    let before = browsed.load(SeqCst);
    let (_, log) = cron(&api, "kinozal/parsealltask").await;
    assert!(log.contains("daily-limit"));
    assert_eq!(browsed.load(SeqCst), before);
    let (status, log) = cron(&api, path).await;
    assert_eq!(status, 503);
    assert!(log.contains("15 - 1\n"));
    assert!(browsed.load(SeqCst) > before);
    assert_eq!(*calls.lock().await, [7100, 7120, 7110]);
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
    let host = serve(source).await;
    config.Anistar.alias = Some(host.clone());
    config.Anistar.reqMinute = -1;
    set_current(config);
    let api = crab_trackers_c::anistar::router();
    let path = "anistar/parse?limit_page=1";
    assert_eq!(cron(&api, path).await, (503, "partial".into()));
    assert_eq!(downloads.load(SeqCst), 1);
    let refusal = last_refusal("anistar", &host).unwrap();
    assert!(matches!(refusal.stage, Stage::Download));
    assert_eq!(refusal.http_status, 403);
    assert!(refusal.retry_at_utc.is_none());
    assert!(last_refusal("anistar", "https://other.test").is_none());
    assert!(parse_status::snapshot()["anistar"].consecutive_failures > 0);
    assert_eq!(cron(&api, path).await, (200, "ok".into()));
    assert_eq!(downloads.load(SeqCst), 2);
    assert!(last_refusal("anistar", &host).is_none());
    assert_eq!(parse_status::snapshot()["anistar"].consecutive_failures, 0);
}

#[tokio::test]
async fn every_release_request_is_spaced_and_a_download_deadline_survives_the_run() {
    let _dir = TestDir::enter().await;
    let times = Arc::new(Mutex::new(Vec::new()));
    let source = Router::new()
        .route(
            "/:category/",
            get(|| async { r#"<a href="/101-anime.html">Show</a>"# }),
        )
        .route(
            "/101-anime.html",
            get(|| async {
                r#"<h1>Show</h1><div id="torrent_42_info">
                <a href="/engine/gettorrent.php?id=42&amp;token=private-query">one</a>
                </div><div id="torrent_43_info"></div>"#
            }),
        )
        .route(
            "/engine/gettorrent.php",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")]) }),
        )
        .layer(axum::middleware::from_fn({
            let times = times.clone();
            move |req: Request<Body>, next: axum::middleware::Next| {
                let times = times.clone();
                async move {
                    times.lock().await.push(std::time::Instant::now());
                    next.run(req).await
                }
            }
        }));
    let host = serve(source).await;
    let mut config = AppOptions::default();
    config.Anistar.alias = Some(host.clone());
    config.Anistar.cookie = Some("session=private-cookie".into());
    config.Anistar.reqMinute = 60;
    set_current(config);

    let api = crab_trackers_c::anistar::router();
    let path = "anistar/parse?limit_page=1";
    assert_eq!(cron(&api, path).await, (503, "unavailable".into()));
    let before = parse_status::snapshot()["anistar"].consecutive_failures;
    let status = last_refusal("anistar", &host).unwrap();
    assert!(matches!(status.stage, Stage::Download));
    assert_eq!(status.http_status, 429);
    assert!(status.retry_at_utc.unwrap() > chrono::Utc::now() + chrono::TimeDelta::minutes(59));
    let checkpoint = std::fs::read_to_string("Data/temp/anistar-release-refusal.json").unwrap();
    for secret in ["private-", "http://", "gettorrent", "101-anime"] {
        assert!(!checkpoint.contains(secret));
    }
    let (code, response) = cron(&api, path).await;
    assert_eq!(code, 200);
    assert!(response.starts_with("paused"), "{response}");
    assert_eq!(
        parse_status::snapshot()["anistar"].consecutive_failures,
        before
    );
    let calls = times.lock().await;
    assert_eq!(calls.len(), 3);
    for pair in calls.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(900));
    }
}

#[tokio::test]
async fn a_slow_release_crawl_resumes_at_the_interrupted_section_page_and_post() {
    let _dir = TestDir::enter().await;
    let records = Arc::new(Mutex::new(Vec::new()));
    let source = Router::new().fallback({
        let records = records.clone();
        move |uri: axum::http::Uri| async move {
            let path = uri.path().trim_matches('/');
            if let Some(id) = path.strip_suffix("-test.html") {
                let id = id.parse::<usize>().unwrap();
                records.lock().await.push(id);
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(10)).await;
                tokio::time::resume();
                return format!(
                    r#"<h1>Release {id}</h1><div id="torrent_{id}_info">
                    <a href="magnet:?xt=urn:btih:{id:040X}">file</a></div>"#
                );
            }
            let section = path.split('/').next().unwrap();
            let index = crab_trackers_c::anistar::categories::ids()
                .position(|slug| slug == section)
                .unwrap();
            let page = usize::from(path.ends_with("page/2"));
            let first = 1000 + (index * 2 + page) * 26;
            // The resumed page now starts with a newly published release.
            let mut ids: Vec<_> = (first..first + 26).collect();
            if first == 1078 && records.lock().await.len() > 78 {
                ids.insert(0, 2000);
            }
            ids.into_iter()
                .map(|id| format!(r#"<a href="/{id}-test.html">Release</a>"#))
                .collect()
        }
    });
    let mut config = AppOptions::default();
    config.Anistar.alias = Some(serve(source).await);
    config.Anistar.reqMinute = -1;
    set_current(config);
    let api = crab_trackers_c::anistar::router();
    let path = "anistar/parse?limit_page=2";

    let start = tokio::time::Instant::now();
    assert_eq!(cron(&api, path).await, (200, "paused".into()));
    assert!(start.elapsed() < Duration::from_secs(900));
    assert_eq!(parse_status::snapshot()["anistar"].consecutive_failures, 0);
    let checkpoint = "Data/temp/anistar-release-position.json";
    let data = std::fs::read_to_string(checkpoint).unwrap();
    assert!(!data.contains("http") && !data.contains("test.html"));
    let saved: serde_json::Value = serde_json::from_str(&data).unwrap();
    assert_eq!(saved["section"], "hentai");
    assert_eq!(saved["page"], 2);
    let first_run = records.lock().await.len();
    assert!(first_run > 78);
    assert_eq!(saved["completed"].as_array().unwrap().len(), first_run - 78);
    assert_eq!(cron(&api, path).await, (200, "ok".into()));
    let mut expected = (1000..1156).collect::<Vec<_>>();
    expected.insert(first_run, 2000);
    assert_eq!(*records.lock().await, expected);
    assert_eq!(std::fs::read_to_string(checkpoint).unwrap(), "null");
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
        .route("/releases/serials/test", get({
            let mode = mode.clone();
            move || {
                let current = mode.load(SeqCst);
                async move {
                    if current == 4 {
                        return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "120")])
                            .into_response();
                    }
                    r#"<h2 class='itemTitle'>Сериал / Series / 2026</h2>
                    <a href='/releases/serials/download/7_abcd' title='one.720p.torrent'>720p (1 GB)</a>"#
                        .into_response()
                }
            }
        }))
        .route("/releases/serials/download/7_abcd", get(|| async { TORRENT }));
    let mut config = AppOptions::default();
    let host = serve(source).await;
    config.Viruseproject.alias = Some(host.clone());
    config.Viruseproject.reqMinute = -1;
    set_current(config);
    let api = crab_trackers_d::viruseproject::router();
    let path = "viruseproject/parse?limit_page=1";
    assert_eq!(cron(&api, path).await, (503, "unavailable".into()));
    assert_eq!(reads.load(SeqCst), 1);
    let refusal = last_refusal("viruseproject", &host).unwrap();
    assert!(matches!(refusal.stage, Stage::Listing));
    assert_eq!(refusal.http_status, 403);
    mode.store(1, SeqCst);
    assert_eq!(cron(&api, path).await, (502, "empty".into()));
    assert!(parse_status::snapshot()["viruseproject"].consecutive_failures >= 5);
    mode.store(2, SeqCst);
    assert_eq!(cron(&api, path).await, (502, "partial".into()));
    mode.store(3, SeqCst);
    assert_eq!(cron(&api, path).await, (200, "ok".into()));
    assert!(last_refusal("viruseproject", &host).is_none());
    assert_eq!(
        parse_status::snapshot()["viruseproject"].consecutive_failures,
        0
    );
    mode.store(4, SeqCst);
    assert_eq!(cron(&api, path).await, (503, "unavailable".into()));
    let refusal = last_refusal("viruseproject", &host).unwrap();
    assert!(matches!(refusal.stage, Stage::Detail));
    assert_eq!(refusal.http_status, 503);
    assert!(refusal.retry_at_utc.unwrap() > chrono::Utc::now() + chrono::TimeDelta::seconds(115));
    let before = reads.load(SeqCst);
    let (code, message) = cron(&api, path).await;
    assert_eq!(code, 200);
    assert!(message.starts_with("paused"));
    assert_eq!(reads.load(SeqCst), before);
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

#[tokio::test]
async fn anibelka_shares_source_pauses_and_resumes_the_unfinished_page() {
    let _dir = TestDir::enter().await;
    let listings = Arc::new(AtomicUsize::new(0));
    let downloads = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/viewforum.php",
            get({
                let listings = listings.clone();
                let mode = mode.clone();
                move |Query(query): Query<HashMap<String, String>>| async move {
                    listings.fetch_add(1, SeqCst);
                    if mode.load(SeqCst) == 0 {
                        return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "2")],
                            "General Error SQL ERROR [ mysqli ] private-database is marked as crashed"
                        ).into_response();
                    }
                    if mode.load(SeqCst) == 2 && query["f"] == "33" {
                        return "General Error SQL ERROR [ mysqli ] private-database".into_response();
                    }
                    r#"<a href="./viewtopic.php?t=10" class="topictitle">[TV] Тест / Test [2026]</a>
                       <a href="./viewtopic.php?t=11" class="topictitle">[uni][sep] Другой / Another [2026]</a>"#
                        .into_response()
                }
            }),
        )
        .route(
            "/viewtopic.php",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                format!(r#"<a href="./download/file.php?id={}" tooltip="Скачать торрент">file</a>"#, q["t"])
            }),
        )
        .route(
            "/download/file.php",
            get({
                let downloads = downloads.clone();
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    assert!(headers.get("cookie").is_none());
                    if downloads.fetch_add(1, SeqCst) == 1 {
                        assert_eq!(q["id"], "11");
                        return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "0")]).into_response();
                    }
                    TORRENT.into_response()
                }
            }),
        );
    let mut config = AppOptions::default();
    let upstream = serve(source).await;
    config.Anibelka.alias = Some(upstream.clone());
    config.Anibelka.reqMinute = -1;
    set_current(config);
    let api = crab_trackers_d::anibelka::router();
    let path = cycle::task_parse_path_for_tracker("anibelka");
    let mut tasks = TaskMap::new();
    // The old cycle could mark an outage as a completed page after three attempts.
    let legacy = cycle::create_cycle("legacy", 2);
    let mut skipped = TaskParse::new(0);
    cycle::mark_done_in_cycle(&mut skipped, &legacy);
    let mut pending = TaskParse::new(1);
    pending.parseAllFailCount = 2;
    tasks.insert("32".into(), vec![skipped, pending]);
    cycle::write_json_atomic(&path, &tasks).unwrap();
    let cycle_path = cycle::cycle_path_for_tracker("anibelka");
    cycle::save_state(&cycle_path, &legacy);
    let initial_map = std::fs::read(&path).unwrap();
    let initial_cycle = std::fs::read(&cycle_path).unwrap();
    assert_eq!(cycle::read_cycle_progress("anibelka").1, 2);

    let (status, body) = cron(&api, "anibelka/parse").await;
    assert_eq!(status, 503);
    assert!(body.contains("HTTP 503 (phpBB SQL error)"));
    assert!(!body.contains("private-database"));
    let pause = crab_trackers_d::anibelka::last_refusal(&upstream).unwrap();
    let saved = std::fs::read_to_string("Data/temp/anibelka-source-pause.json").unwrap();
    assert!(saved.contains("503") && !saved.contains("private-database"));
    assert_eq!(cron(&api, "anibelka/parselatest").await.0, 503);
    for job in ["anibelka/parsealltask", "anibelka/updatetasksparse"] {
        assert_eq!(cron(&api, job).await, (200, "paused".into()));
    }
    let resume = crab_ops::maintenance::resume::resume_with(vec![Arc::new(
        crab_trackers_d::anibelka::Starter,
    )])
    .await;
    assert_eq!(resume["started"], 0);
    assert_eq!(resume["jobs"][0]["result"], "paused");
    assert_eq!(resume["jobs"][0]["pending"], 2);
    assert!(trackers::get_active_jobs().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), initial_map);
    assert_eq!(std::fs::read(&cycle_path).unwrap(), initial_cycle);
    assert_eq!(listings.load(SeqCst), 1);
    assert_eq!(parse_status::snapshot()["anibelka"].consecutive_failures, 1);

    mode.store(1, SeqCst);
    let wait = (pause.until - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    tokio::time::sleep(wait + Duration::from_millis(10)).await;
    let latest = "anibelka/parselatest?pages=1";
    assert_eq!(cron(&api, latest).await.0, 503);
    // Migration belongs to the first admitted crawl, even if a download fails.
    let queue: TaskMap = trackers::read_json_file(&path).unwrap();
    assert!(queue["32"].iter().all(|s| s.parseAllFailCount == 0));
    let (active, pending, _) = cycle::read_cycle_progress("anibelka");
    assert_eq!(pending, 2);
    assert!(active.unwrap().ConfirmedPagesOnly);
    assert_eq!(cron(&api, latest).await.0, 200);
    assert_eq!(downloads.load(SeqCst), 3);
    assert_eq!(cycle::read_cycle_progress("anibelka").1, 1);
    let key = crab_core::fdb::key_db("Другой", "Another");
    let stored = crab_core::fdb::open_read(&key, false, false);
    let second = &stored[&format!("{upstream}/viewtopic.php?t=11")];
    assert_eq!(second.name, "Другой");
    assert_eq!(second.originalname, "Another");
    assert_eq!(second.relased, 2026);
    assert_eq!(second.size, 12.0);
    assert!(crab_core::util::magnet_infohash(&second.magnet).is_some());
    assert!(crab_trackers_d::anibelka::last_refusal(&upstream).is_none());

    // If the second forum fails with HTTP 200, even the first forum's smaller
    // pager must not truncate the existing queue.
    mode.store(2, SeqCst);
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(cron(&api, "anibelka/updatetasksparse").await.0, 200);
    wait_for_jobs().await;
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert_eq!(cron(&api, latest).await.0, 503);
    let pause = crab_trackers_d::anibelka::last_refusal(&upstream).unwrap();
    assert_eq!(pause.reason(), "HTTP 200 (phpBB SQL error)");
    assert!(pause.until > chrono::Utc::now() + chrono::Duration::minutes(14));
}

#[tokio::test]
async fn anibelka_rotates_slow_fresh_sections_before_the_cron_timeout() {
    let _dir = TestDir::enter().await;
    let downloads = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/viewforum.php",
            get(|Query(q): Query<HashMap<String, usize>>| async move {
                let mut html = String::new();
                for position in 1..=15 {
                    let id = q["f"] * 100 + position;
                    html.push_str(&format!(
                        r#"<a href="./viewtopic.php?t={id}" class="topictitle">[TV] Title {id} [2026]</a>"#
                    ));
                }
                html
            }),
        )
        .route(
            "/viewtopic.php",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                // Four full sections fit. The fifth advances the virtual clock
                // beyond 14 minutes while its next topic is still in flight.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(13)).await;
                tokio::time::resume();
                format!(
                    r#"<a href="./download/file.php?id={}" tooltip="Скачать торрент">file</a>"#,
                    q["t"]
                )
            }),
        )
        .route(
            "/download/file.php",
            get({
                let downloads = downloads.clone();
                move || async move {
                    downloads.fetch_add(1, SeqCst);
                    TORRENT
                }
            }),
        );
    let mut config = AppOptions::default();
    config.Anibelka.alias = Some(serve(source).await);
    config.Anibelka.reqMinute = -1;
    set_current(config);
    let api = crab_trackers_d::anibelka::router();

    for (first, next) in [("32", "37"), ("37", "36")] {
        let start = tokio::time::Instant::now();
        let (status, body) = cron(&api, "anibelka/parse").await;
        assert_eq!(status, 200, "{body}");
        assert!(start.elapsed() < Duration::from_secs(900));
        assert!(body.starts_with(&format!("{first} - 0\n")), "{body}");
        assert!(
            body.ends_with(&format!("after 4/5 categories, next forum={next}\n")),
            "{body}"
        );
    }
    // Topics saved before interruption are reusable, including in section 37.
    assert_eq!(downloads.load(SeqCst), 75);
}

const ATOM_CURSOR: &str = "Data/temp/rutracker_atomCursor.json";

async fn rutracker_feed(source: Router) -> Router {
    let upstream = serve(source).await;
    let mut config = AppOptions::default();
    config.Rutracker.feedUrl = Some(format!("{upstream}/feeds"));
    config.Rutracker.alias = Some(upstream);
    config.Rutracker.reqMinute = -1;
    config.flaresolverr.enable = false;
    config.logParsers = false;
    set_current(config);
    crab_trackers_b::rutracker::router()
}

fn empty_feed(id: &str) -> String {
    format!(r#"<feed xmlns="http://www.w3.org/2005/Atom"><id>tag:test:/f/{id}</id></feed>"#)
}

fn next_forum() -> String {
    let saved = std::fs::read_to_string(ATOM_CURSOR).unwrap();
    assert!(!saved.contains("http"));
    let state: serde_json::Value = serde_json::from_str(&saved).unwrap();
    state["nextForum"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn rutracker_resumes_a_disconnected_hourly_parse_at_the_first_missing_forum() {
    let _dir = TestDir::enter().await;
    let blocked = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let source = Router::new().route(
        "/feeds/:file",
        get({
            let blocked = blocked.clone();
            let calls = calls.clone();
            move |Path(file): Path<String>| async move {
                let id = file.strip_suffix(".atom").unwrap();
                if calls.fetch_add(1, SeqCst) == 184 {
                    blocked.notify_one();
                    std::future::pending::<()>().await;
                }
                empty_feed(id)
            }
        }),
    );
    let api = rutracker_feed(source).await;
    // Drop the handler while forum 592 is in flight, as with curl --max-time.
    tokio::select! {
        _ = blocked.notified() => {}
        result = cron(&api, "rutracker/parse") => panic!("unexpected completion: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(30)) => panic!("feed did not reach forum 592"),
    }
    assert_eq!(next_forum(), "592");
    let saved = std::fs::read(ATOM_CURSOR).unwrap();
    assert_eq!(cron(&api, "rutracker/parse?cat=22").await.0, 200);
    let (status, manual) = cron(&api, "rutracker/parse?maxtopics=1").await;
    assert_eq!(status, 200);
    assert!(manual.starts_with("549 - 0 - True\n"));
    assert_eq!(cron(&api, "rutracker/parse?cat=22&page=1").await.0, 502);
    assert_eq!(std::fs::read(ATOM_CURSOR).unwrap(), saved);

    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 200);
    let mut ids = crab_trackers_b::rutracker::categories::ids();
    ids.rotate_left(184);
    let expected: Vec<_> = ids.iter().map(|id| format!("{id} - 0 - True")).collect();
    assert_eq!(body.lines().collect::<Vec<_>>(), expected);
    assert_eq!(next_forum(), "592");
}

#[tokio::test]
async fn rutracker_retries_a_timed_out_second_feed_in_the_same_run() {
    let _dir = TestDir::enter().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let source = Router::new().route(
        "/feeds/:file",
        get({
            let requests = requests.clone();
            move |Path(file): Path<String>| async move {
                let forum = file.strip_suffix(".atom").unwrap();
                let second = {
                    let mut seen = requests.lock().await;
                    seen.push(forum.to_owned());
                    seen.len() == 2
                };
                if second {
                    assert_eq!(next_forum(), "22");
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(31)).await;
                    tokio::time::resume();
                    std::future::pending::<()>().await;
                }
                empty_feed(forum)
            }
        }),
    );
    let api = rutracker_feed(source).await;
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.lines().count(), 242);
    assert!(!body.contains("False"));
    let mut expected = crab_trackers_b::rutracker::categories::ids();
    expected.insert(1, "22");
    assert_eq!(*requests.lock().await, expected);
    assert_eq!(next_forum(), "549");
    assert_eq!(
        parse_status::snapshot()["rutracker"].consecutive_failures,
        0
    );
}

#[tokio::test]
async fn rutracker_stops_after_three_transport_failures_and_keeps_the_cursor() {
    let _dir = TestDir::enter().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let source = Router::new().route(
        "/feeds/:file",
        get({
            let attempts = attempts.clone();
            move |Path(file): Path<String>| async move {
                let forum = file.strip_suffix(".atom").unwrap();
                if forum != "22" {
                    return empty_feed(forum).into_response();
                }
                attempts.fetch_add(1, SeqCst);
                let chunks = futures::stream::iter([
                    Ok("<feed>"),
                    Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
                ]);
                Body::from_stream(chunks).into_response()
            }
        }),
    );
    let api = rutracker_feed(source).await;
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 502);
    assert_eq!(body, "549 - 0 - True\n22 - 0 - False\n");
    assert_eq!(attempts.load(SeqCst), 3);
    assert_eq!(next_forum(), "22");
    assert_eq!(
        parse_status::snapshot()["rutracker"].consecutive_failures,
        1
    );
}

#[tokio::test]
async fn rutracker_stops_retrying_on_http_backoff_and_oversized_feeds() {
    let _dir = TestDir::enter().await;
    let reads = Arc::new(AtomicUsize::new(0));
    let source = Router::new().route(
        "/feeds/:file",
        get({
            let reads = reads.clone();
            move || async move {
                match reads.fetch_add(1, SeqCst) {
                    0 => "x".repeat(2_000_001).into_response(),
                    1 => {
                        let chunks = futures::stream::iter([
                            Ok("<feed>"),
                            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
                        ]);
                        Body::from_stream(chunks).into_response()
                    }
                    _ => {
                        (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "120")]).into_response()
                    }
                }
            }
        }),
    );
    let api = rutracker_feed(source).await;
    let path = "rutracker/parse?cat=22";
    assert_eq!(cron(&api, path).await.0, 502);
    assert_eq!(reads.load(SeqCst), 1);
    assert_eq!(cron(&api, path).await.0, 503);
    assert_eq!(cron(&api, path).await.0, 503);
    assert_eq!(reads.load(SeqCst), 3);
}

#[tokio::test]
async fn rutracker_bounds_slow_hourly_feeds_without_starving_the_tail() {
    let _dir = TestDir::enter().await;
    let malformed = Arc::new(AtomicBool::new(false));
    let source = Router::new().route(
        "/feeds/:file",
        get({
            let malformed = malformed.clone();
            move |Path(file): Path<String>| async move {
                // Select the response at arrival. Advancing the clock can cancel
                // this request and start the next run before the handler returns.
                let broken = malformed.swap(false, SeqCst);
                // Advance only the simulated wait for this feed. Keep loopback I/O on real time.
                tokio::time::pause();
                tokio::time::advance(Duration::from_millis(19_500)).await;
                tokio::time::resume();
                if broken {
                    return "<feed>".to_owned();
                }
                empty_feed(file.strip_suffix(".atom").unwrap())
            }
        }),
    );
    let api = rutracker_feed(source).await;
    let ids = crab_trackers_b::rutracker::categories::ids();
    let mut visited = Vec::new();
    for _ in 0..2 {
        let started = tokio::time::Instant::now();
        let (status, body) = cron(&api, "rutracker/parse").await;
        assert_eq!(status, 200);
        assert!(started.elapsed() < Duration::from_secs(46 * 60));
        let mut lines = body.lines();
        let pause = lines.next_back().unwrap();
        assert!(pause.starts_with("Atom time budget reached"));
        assert!(pause.ends_with(&format!("next forum={}", next_forum())));
        let before = visited.len();
        for line in lines {
            visited.push(line.strip_suffix(" - 0 - True").unwrap().to_owned());
        }
        assert!((137..=139).contains(&(visited.len() - before)));
        assert_eq!(next_forum(), ids[visited.len() % ids.len()]);
        assert_eq!(
            parse_status::snapshot()["rutracker"].consecutive_failures,
            0
        );
    }
    let expected: Vec<_> = ids.iter().copied().cycle().take(visited.len()).collect();
    assert_eq!(visited, expected);

    // A scheduled pause must not hide a genuine failure earlier in the run.
    let first = next_forum();
    malformed.store(true, SeqCst);
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert!(body.starts_with(&format!("{first} - 0 - False\n")));
    assert_eq!(status, 502);
    assert!(body.contains("Atom time budget reached"));
}

#[tokio::test]
async fn rutracker_respects_source_pauses_and_recovers_from_a_stale_atom_cursor() {
    let _dir = TestDir::enter().await;
    let reads = Arc::new(AtomicUsize::new(0));
    let source = Router::new().route(
        "/feeds/:file",
        get({
            let reads = reads.clone();
            move |Path(file): Path<String>| async move {
                reads.fetch_add(1, SeqCst);
                if file == "22.atom" {
                    return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "120")])
                        .into_response();
                }
                empty_feed(file.strip_suffix(".atom").unwrap()).into_response()
            }
        }),
    );
    let api = rutracker_feed(source).await;
    std::fs::write(ATOM_CURSOR, "{").unwrap();
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 503);
    assert!(body.starts_with("549 - 0 - True\n22 - 0 - deferred"));
    assert_eq!(next_forum(), "22");
    assert_eq!(cron(&api, "rutracker/parse").await.0, 503);
    assert_eq!(reads.load(SeqCst), 2);
    assert_eq!(next_forum(), "22");

    let new_source = Router::new()
        .route("/feeds/549.atom", get(|| async { empty_feed("549") }))
        .fallback(|| async { StatusCode::BAD_GATEWAY });
    let api = rutracker_feed(new_source).await;
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 502);
    assert_eq!(body, "549 - 0 - True\n22 - 0 - False\n");
    assert_eq!(next_forum(), "22");

    // Retry once at the front. A persistently unavailable forum must not
    // keep the other feeds out of the rotation.
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 502);
    assert_eq!(body, "22 - 0 - False\n");
    assert_eq!(next_forum(), "1666");
}

#[tokio::test]
async fn rutracker_reports_an_unwritable_atom_cursor_without_discarding_feeds() {
    let _dir = TestDir::enter().await;
    std::fs::create_dir(ATOM_CURSOR).unwrap();
    let source = Router::new()
        .route("/feeds/549.atom", get(|| async { empty_feed("549") }))
        .route("/feeds/22.atom", get(|| async { empty_feed("22") }))
        .fallback(|| async { StatusCode::BAD_GATEWAY });
    let api = rutracker_feed(source).await;
    let (status, body) = cron(&api, "rutracker/parse").await;
    assert_eq!(status, 500);
    assert!(body.contains("549 - 0 - True"));
    assert!(body.contains("22 - 0 - True"));
    assert_eq!(body.matches("error: could not save Atom cursor").count(), 1);
}

#[tokio::test]
async fn rutracker_retries_only_the_refused_topic_and_respects_host_limits() {
    let _dir = TestDir::enter().await;
    let refused = Arc::new(AtomicUsize::new(0));
    let healthy = Arc::new(AtomicUsize::new(0));
    let listings = Arc::new(AtomicUsize::new(0));
    let source = Router::new()
        .route(
            "/forum/viewforum.php",
            get({
                let listings = listings.clone();
                move || async move {
                    let blocked = if listings.fetch_add(1, SeqCst) < 2 { 41 } else { 43 };
                    let mut html = String::new();
                    for id in [blocked, 42] {
                        html.push_str(&format!(
                            r#"<div class="torTopic"><a id="tt-{id}" href="viewtopic.php?t={id}">Сериал / Series / Сезон: 1 (Director) [2026, WEB-DL]</a>
                            <p>2026-11-02 13:45</p><a class="dl-stub">9 GB</a></div>"#
                        ));
                    }
                    html
                }
            }),
        )
        .route(
            "/forum/viewtopic.php",
            get({
                let refused = refused.clone();
                let healthy = healthy.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    match q["t"].as_str() {
                        "41" => {
                            refused.fetch_add(1, SeqCst);
                            StatusCode::FORBIDDEN.into_response()
                        }
                        "42" => {
                            healthy.fetch_add(1, SeqCst);
                            r#"<a href="magnet:?xt=urn:btih:00112233445566778899aabbccddeeff00112233" class="magnet-link">download</a>"#
                                .into_response()
                        }
                        _ => (StatusCode::FORBIDDEN, [("retry-after", "30")]).into_response(),
                    }
                }
            }),
        );
    let mut config = AppOptions::default();
    config.Rutracker.alias = Some(serve(source).await);
    config.Rutracker.reqMinute = -1;
    config.Rutracker.topicFetchAttempts = 5;
    set_current(config);
    let path = cycle::task_parse_path_for_tracker("rutracker");
    let mut tasks = TaskMap::new();
    tasks.insert("842".into(), vec![TaskParse::new(1)]);
    cycle::write_json_atomic(&path, &tasks).unwrap();
    let api = crab_trackers_b::rutracker::router();

    assert_eq!(cron(&api, "rutracker/parsealltask").await.0, 200);
    wait_for_jobs().await;
    assert_eq!(cycle::read_cycle_progress("rutracker").1, 1);
    let queue: TaskMap = trackers::read_json_file(&path).unwrap();
    let slot = &queue["842"][0];
    assert!(slot.parseAllDeferredAt.is_some());
    assert_eq!(slot.parseAllFailCount, 0);

    let latest = "rutracker/parselatest?pages=1";
    assert_eq!(cron(&api, latest).await.0, 502);
    assert_eq!(refused.load(SeqCst), 1);
    assert_eq!(healthy.load(SeqCst), 1);
    let key = crab_core::fdb::key_for_torrent("Сериал", "Series");
    let db = crab_core::fdb::open_read(&key, false, false);
    assert!(db.contains_key("https://rutracker.org/forum/viewtopic.php?t=42"));
    assert!(!db.contains_key("https://rutracker.org/forum/viewtopic.php?t=41"));

    assert_eq!(cron(&api, latest).await.0, 503);
    assert_eq!(cron(&api, latest).await.0, 503);
    assert_eq!(listings.load(SeqCst), 3);
    assert_eq!(cycle::read_cycle_progress("rutracker").1, 1);
}
