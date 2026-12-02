// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Form, State};
use axum::http::{header, HeaderMap, Uri};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb;
use crab_core::models::{TaskMap, TaskParse};
use crab_core::trackers::{self, cycle, login_status, parse_status};
use crab_trackers_b::toloka;

const MAP: &str = "Data/temp/toloka_taskParse.json";
const LOGIN: &str = r#"<html lang="uk"><input type="password" name="password"></html>"#;
const EMPTY: &str =
    r#"<html><table class="forumline"><th class="topicsort">Теми</th></table></html>"#;
const LIST: &str = r#"<html><table class="forumline"><tr>
<td><a href="/t700099" class="topictitle">Ваяна / Moana (2026) WEB-DL</a></td>
<td><span class="seedmed"><b>29</b></span><span class="leechmed"><b>12</b></span></td>
<td><a href="/download.php?id=715016">21.39 GB</a></td>
<td><span class="postdetails">2026-09-08 16:58</span></td></tr></table>
<span class="navigation"><b>1</b> <a href="/f96-90?sort=8">2</a></span></html>"#;

#[derive(Default)]
struct Upstream {
    logins: AtomicUsize,
    forums: AtomicUsize,
    second_pages: AtomicUsize,
    downloads: AtomicUsize,
    valid_file: AtomicBool,
    expired: AtomicBool,
}

fn signed_in(headers: &HeaderMap) -> bool {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .any(|pair| pair.trim() == "toloka_sid=test-account")
}

async fn login(
    State(state): State<Arc<Upstream>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    state.logins.fetch_add(1, Relaxed);
    let session = if form.get("username").is_some_and(|s| s == "demo")
        && form.get("password").is_some_and(|s| s == "test-only")
    {
        "toloka_sid=test-account; Path=/"
    } else {
        "toloka_sid=guest; Path=/"
    };
    let mut response = Redirect::to("/").into_response();
    response
        .headers_mut()
        .append(header::SET_COOKIE, session.parse().unwrap());
    response.headers_mut().append(
        header::SET_COOKIE,
        "toloka_data=demo; Path=/".parse().unwrap(),
    );
    response
}

async fn forum(State(state): State<Arc<Upstream>>, uri: Uri, headers: HeaderMap) -> Response {
    state.forums.fetch_add(1, Relaxed);
    if !signed_in(&headers) || state.expired.load(Relaxed) {
        return Redirect::to("/login.php").into_response();
    }
    match uri.path() {
        "/f96" => Html(LIST).into_response(),
        "/f96-90" => {
            state.second_pages.fetch_add(1, Relaxed);
            Html(EMPTY).into_response()
        }
        "/download.php" => {
            state.downloads.fetch_add(1, Relaxed);
            if state.valid_file.load(Relaxed) {
                b"d4:infod6:lengthi2048e4:name5:helloee"
                    .as_slice()
                    .into_response()
            } else {
                Html("broken torrent").into_response()
            }
        }
        path if path
            .strip_prefix("/f")
            .and_then(|n| n.parse::<u16>().ok())
            .is_some() =>
        {
            Html(EMPTY).into_response()
        }
        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve(app: Router) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    format!("http://{address}")
}

async fn wait_job() {
    tokio::time::timeout(Duration::from_secs(5), async {
        while trackers::has_active_job("toloka", None) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn request(url: &str, action: &str) -> (u16, String) {
    let body = reqwest::get(format!("{url}/cron/toloka/{action}"))
        .await
        .unwrap();
    (body.status().as_u16(), body.text().await.unwrap())
}

#[tokio::test]
async fn login_failures_preserve_the_archive_and_recovery_indexes_a_torrent() {
    let original = std::env::current_dir().unwrap();
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-toloka-{now}"));
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    let state = Arc::new(Upstream::default());
    let upstream = Router::new()
        .route(
            "/",
            get(|headers: HeaderMap| async move {
                if signed_in(&headers) {
                    Html(r#"<a href="login.php?logout=true">Вихід</a>"#)
                } else {
                    Html(LOGIN)
                }
            }),
        )
        .route("/login.php", post(login).get(|| async { Html(LOGIN) }))
        .fallback(forum)
        .with_state(state.clone());
    let mut options = AppOptions::default();
    options.Toloka.host = serve(upstream).await;
    options.Toloka.reqMinute = -1;
    options.logParsers = false;
    set_current(options.clone());
    crab_trackers_b::init();
    let cron = serve(toloka::router()).await;
    let mut initial = TaskMap::new();
    initial.insert("96".into(), vec![TaskParse::new(0), TaskParse::new(1)]);
    cycle::write_json_atomic(MAP, &initial).unwrap();
    let before = std::fs::read(MAP).unwrap();

    assert_eq!(request(&cron, "parse?page=-1").await.0, 400);
    for action in ["parse", "parselatest", "parsealltask", "updatetasksparse"] {
        let (status, reason) = request(&cron, action).await;
        assert_eq!(status, 503, "{action}");
        assert!(reason.contains("login and password"), "{reason}");
    }
    assert_eq!(state.logins.load(Relaxed), 0);
    assert_eq!(state.forums.load(Relaxed), 0);
    assert_eq!(std::fs::read(MAP).unwrap(), before);
    assert!(!parse_status::snapshot().contains_key("toloka"));

    options.Toloka.login.u = Some("demo".into());
    assert!(!toloka::configured(&options.Toloka));
    options.Toloka.login.p = Some("incorrect".into());
    set_current(options.clone());
    assert_eq!(request(&cron, "parse").await.0, 503);
    assert_eq!(request(&cron, "updatetasksparse").await.0, 503);
    assert_eq!(state.logins.load(Relaxed), 1);
    assert!(!login_status::get("toloka").unwrap().ok);
    assert_eq!(std::fs::read(MAP).unwrap(), before);

    options.Toloka.login.p = Some("test-only".into());
    set_current(options.clone());
    assert_eq!(login_status::check("toloka").await, Some(Ok(())));
    assert_eq!(request(&cron, "parselatest?pages=1").await.0, 502);
    assert!(fdb::master_db_snapshot().is_empty());
    for _ in 0..3 {
        assert_eq!(request(&cron, "parsealltask").await.0, 200);
        wait_job().await;
    }
    let (cycle, pending, total) = cycle::read_cycle_progress("toloka");
    assert!(cycle.unwrap().ConfirmedPagesOnly);
    assert_eq!((pending, total), (1, 2));
    assert!(state.second_pages.load(Relaxed) > 0);

    state.valid_file.store(true, Relaxed);
    assert_eq!(request(&cron, "parselatest?pages=2").await.0, 200);
    let shards = fdb::master_db_snapshot();
    assert_eq!(shards.len(), 1);
    let rows = fdb::read_shard(&fdb::path_for_key(&shards[0].0)).unwrap();
    assert!(rows
        .values()
        .any(|t| t.trackerName == "toloka" && t.magnet.starts_with("magnet:?xt=urn:btih:")));
    assert_eq!(cycle::read_cycle_progress("toloka").1, 0);
    let downloads = state.downloads.load(Relaxed);
    assert_eq!(request(&cron, "parse").await.0, 200);
    assert_eq!(state.downloads.load(Relaxed), downloads);

    let healthy = parse_status::snapshot()["toloka"].last_success;
    let confirmed = std::fs::read(MAP).unwrap();
    state.expired.store(true, Relaxed);
    assert_eq!(request(&cron, "updatetasksparse").await.0, 200);
    wait_job().await;
    assert_eq!(request(&cron, "parse").await.0, 503);
    assert_eq!(std::fs::read(MAP).unwrap(), confirmed);
    assert_eq!(parse_status::snapshot()["toloka"].last_success, healthy);
    assert_eq!(parse_status::snapshot()["toloka"].consecutive_failures, 0);
    assert!(!login_status::get("toloka").unwrap().ok);

    state.expired.store(false, Relaxed);
    options.Toloka.login = Default::default();
    options.Toloka.cookie = Some("toloka_sid=test-account".into());
    set_current(options.clone());
    assert_eq!(request(&cron, "updatetasksparse").await.0, 200);
    wait_job().await;
    let map: TaskMap = trackers::read_json_file(MAP).unwrap();
    assert_eq!(map.len(), 22);
    assert_eq!(map["96"].len(), 2);
    assert!(login_status::get("toloka").unwrap().ok);
    assert_eq!(state.logins.load(Relaxed), 2);

    options.Toloka.cookie = Some("toloka_sid=guest".into());
    options.Toloka.login.u = Some("demo".into());
    options.Toloka.login.p = Some("test-only".into());
    set_current(options);
    assert_eq!(login_status::check("toloka").await, Some(Ok(())));
    assert_eq!(state.logins.load(Relaxed), 3);

    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
