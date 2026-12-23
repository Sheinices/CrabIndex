// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::extract::{Path, Query};
use axum::http::{header::RETRY_AFTER, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{routing::get, Router};
use crab_core::config::{set_current, AppOptions};
use crab_core::models::{TaskMap, TaskParse};
use crab_core::trackers::{self, cycle, parse_status};
use crab_trackers_a::{megapeer, nnmclub, torrentby};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn portal(Query(query): Query<HashMap<String, String>>) -> Response {
    match query.get("start").map(String::as_str) {
        Some("25") => Redirect::temporary("/forum/viewtopic.php?t=1626984").into_response(),
        Some("50") => r#"<title>NNM-Club</title><div class="paginport nav"><a href="viewtopic.php?t=1626984">FAQ</a></div>"#.into_response(),
        _ => "<title>Sign in :: NNM-Club</title>".into_response(),
    }
}

async fn torrent_listing(
    Path(cat): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> &'static str {
    if q.get("page").map(String::as_str) != Some("1") {
        return "<title>Unavailable</title>";
    }
    if cat == "films" {
        include_str!("fixtures/torrentby/browse_films.html")
    } else {
        include_str!("fixtures/torrentby/browse_series_empty.html")
    }
}

// Advance only the local rate-limit sleep. The HTTP request runs with real time.
async fn after_browse_delay<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::time::pause();
    let handle = tokio::spawn(future);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(91)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn cron_distinguishes_portal_limits_failed_reads_and_source_refusals() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-source-health-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let upstream = serve(
        Router::new()
            .route("/forum/portal.php", get(portal))
            .route(
                "/forum/viewtopic.php",
                get(|| async { "<title>FAQ :: NNM-Club</title>" }),
            )
            .route(
                "/browse.php",
                get({
                    let reads = reads.clone();
                    move || {
                        let first = reads.fetch_add(1, SeqCst) == 0;
                        async move {
                            if first {
                                (
                                    StatusCode::FORBIDDEN,
                                    [(RETRY_AFTER, "3")],
                                    "error code: 1006",
                                )
                                    .into_response()
                            } else {
                                r#"<div id="logo"></div>"#.into_response()
                            }
                        }
                    }
                }),
            )
            .route("/:category/", get(torrent_listing)),
    )
    .await;
    let mut cfg = AppOptions::default();
    cfg.Megapeer.alias = Some(upstream.clone());
    cfg.TorrentBy.alias = Some(upstream.clone());
    cfg.NNMClub.alias = Some(upstream.clone());
    cfg.logParsers = false;
    set_current(cfg);
    let api = serve(
        nnmclub::router()
            .merge(torrentby::router())
            .merge(megapeer::router()),
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let get = |path: &str| client.get(format!("{api}/cron/{path}")).send();

    assert_eq!(get("nnmclub/parse?page=0").await.unwrap().status(), 502);
    let failed = parse_status::snapshot()["nnmclub"].clone();
    assert_eq!(failed.consecutive_failures, 13);
    assert_eq!(get("nnmclub/parse?page=1").await.unwrap().status(), 200);
    let limit = parse_status::snapshot()["nnmclub"].clone();
    assert_eq!(limit.consecutive_failures, failed.consecutive_failures);
    assert_eq!(limit.last_attempt, failed.last_attempt);
    assert!(limit.last_success.is_none());
    assert_eq!(get("nnmclub/parse?page=2").await.unwrap().status(), 200);
    let recovered = parse_status::snapshot()["nnmclub"].clone();
    assert_eq!(recovered.consecutive_failures, 0);
    assert_eq!(get("nnmclub/parse?page=1").await.unwrap().status(), 200);
    assert_eq!(
        parse_status::snapshot()["nnmclub"].last_success,
        recovered.last_success
    );
    assert_eq!(parse_status::snapshot()["nnmclub"].consecutive_failures, 0);

    assert_eq!(get("torrentby/parse?page=0").await.unwrap().status(), 502);
    assert_eq!(
        parse_status::snapshot()["torrentby"].consecutive_failures,
        9
    );
    assert_eq!(get("torrentby/parse?page=1").await.unwrap().status(), 200);
    assert_eq!(
        parse_status::snapshot()["torrentby"].consecutive_failures,
        0
    );
    assert!(!crab_core::fdb::master_db_snapshot().is_empty());

    let task_path = cycle::task_parse_path_for_tracker("megapeer");
    let tasks = TaskMap::from([("79".to_owned(), vec![TaskParse::new(0)])]);
    cycle::write_json_atomic(&task_path, &tasks).unwrap();
    let before = std::fs::read(&task_path).unwrap();
    let rejection = after_browse_delay(megapeer::parse(0)).await;
    assert!(rejection.contains("HTTP 403 (Cloudflare 1006)"));
    assert_eq!(get("megapeer/parse").await.unwrap().status(), 503);
    let pause = megapeer::last_refusal(&upstream).unwrap();
    assert_eq!(pause.reason(), "HTTP 403 (Cloudflare 1006)");
    let saved: serde_json::Value =
        trackers::read_json_file("Data/temp/megapeer-source-pause.json").unwrap();
    assert_eq!(saved["code"], 1006);
    assert_eq!(saved["origin"], upstream);
    assert_eq!(
        get("megapeer/parselatest?pages=1").await.unwrap().status(),
        503
    );

    assert_eq!(megapeer::parse_all_task(), "paused");
    assert_eq!(megapeer::update_tasks_parse(), "paused");
    assert!(trackers::get_active_jobs().is_empty());
    let (cycle, pending, _) = cycle::read_cycle_progress("megapeer");
    assert!(cycle.is_none());
    assert_eq!(pending, 1);
    assert_eq!(std::fs::read(&task_path).unwrap(), before);
    let saved_tasks: TaskMap = trackers::read_json_file(&task_path).unwrap();
    assert_eq!(saved_tasks["79"][0].parseAllFailCount, 0);
    assert_eq!(reads.load(SeqCst), 1);
    assert_eq!(parse_status::snapshot()["megapeer"].consecutive_failures, 1);

    let wait = (pause.until - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    tokio::time::sleep(wait + Duration::from_millis(20)).await;
    assert!(megapeer::last_refusal(&upstream).is_some());
    let recovered = after_browse_delay(async {
        megapeer::parser::parse_page("79".to_owned(), 0, CancellationToken::new()).await
    })
    .await
    .unwrap();
    assert!(recovered);
    assert_eq!(reads.load(SeqCst), 2);
    assert!(megapeer::last_refusal(&upstream).is_none());
    assert_eq!(parse_status::snapshot()["megapeer"].consecutive_failures, 0);

    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
