// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! The first page request stays in flight until the test releases it.

use axum::{extract::State, routing::post, Json, Router};
use crab_cloudflare::{backoff, clearance, fetch_async, recycle_session};
use crab_core::config::{set_current, AppOptions};
use crab_core::net::{cf, http, Req};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

// Configuration and browser state are shared within this test binary.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct Solver {
    started: Notify,
    release: Notify,
    creating: Notify,
    created: Notify,
    pages: Mutex<Vec<String>>,
    sessions: Mutex<Vec<String>>,
}

async fn reply(State(solver): State<Arc<Solver>>, Json(cmd): Json<Value>) -> Json<Value> {
    let session = cmd["session"].as_str().unwrap_or_default();
    match cmd["cmd"].as_str().unwrap() {
        "sessions.list" => {
            return Json(json!({"status": "ok", "sessions": solver.sessions.lock().clone()}));
        }
        "sessions.create" => {
            solver.sessions.lock().push(session.to_owned());
            if session == "crabindex-setup_test" {
                solver.creating.notify_one();
                solver.created.notified().await;
            }
            return Json(json!({"status": "ok"}));
        }
        "sessions.destroy" => {
            solver.sessions.lock().retain(|s| s != session);
            return Json(json!({"status": "ok"}));
        }
        "request.get" | "request.post" => {}
        _ => return Json(json!({"status": "error"})),
    }

    let url = cmd["url"].as_str().unwrap();
    let first = {
        let mut pages = solver.pages.lock();
        pages.push(url.to_owned());
        pages.len() == 1
    };
    if first {
        solver.started.notify_one();
        solver.release.notified().await;
    }
    if url.ends_with("/timeout") {
        return Json(json!({"status": "error", "message": "Timeout after 300.0 seconds."}));
    }
    if url.ends_with("/crash") {
        return Json(json!({"status": "error", "message": "tab crashed"}));
    }
    Json(json!({"status": "ok", "solution": {"status": 200, "response": "page"}}))
}

async fn start() -> Arc<Solver> {
    let solver = Arc::new(Solver::default());
    let app = Router::new()
        .route("/v1", post(reply))
        .with_state(solver.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = AppOptions::default();
    config.flaresolverr.url = format!("http://{}/v1", listener.local_addr().unwrap());
    config.cffetch.enable = false;
    set_current(config);
    backoff::reset();
    crab_cloudflare::init();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    solver
}

async fn get(url: &str) -> Option<String> {
    fetch_async(url, None, None, &[]).await
}

const SLOW: &str = "https://slow.test/timeout";
const OTHER: &str = "https://other.test/page";

#[tokio::test]
async fn timeout_streak_stops_retries_and_pauses_only_one_host() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    solver.release.notify_one();
    let url = "https://stalled.test/timeout";
    let session = || {
        clearance::sessions_snapshot()
            .into_iter()
            .find(|s| s["host"] == "stalled.test")
            .unwrap()
    };

    assert!(get(url).await.is_none());
    assert!(backoff::active().is_empty(), "one request and its retry");
    assert_eq!(session()["consecutiveTimeouts"], 2);
    assert_eq!(solver.sessions.lock().len(), 1);
    assert!(get(url).await.is_none());
    let pauses = backoff::active();
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].host, "stalled.test");
    assert_eq!(pauses[0].window_requests, 3);
    assert_eq!(pauses[0].timeout_streak, 3);
    assert!(cf::retry_at(url).is_some());
    assert!(get(url).await.is_none());
    assert!(clearance::post_form_async(url, "a=b").await.is_none());
    let closed = session();
    assert_eq!(closed["consecutiveTimeouts"], 3);
    assert_eq!(closed["alive"], false);
    assert_eq!(closed["cleanupPending"], false);
    assert!(solver.sessions.lock().is_empty());
    let stats = crab_cloudflare::stats::hosts()
        .into_iter()
        .find(|h| h.host == "stalled.test")
        .unwrap();
    assert_eq!(stats.browser_timeouts, 3);
    assert_eq!(stats.sessions_created, 1);
    assert_eq!(stats.sessions_recycled, 1);
    assert_eq!(get(OTHER).await.as_deref(), Some("page"));
    assert_eq!(solver.pages.lock().as_slice(), [url, url, url, OTHER]);
}

#[tokio::test]
async fn login_timeouts_are_reported_by_the_status_api_and_can_be_cleared() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    solver.release.notify_one();
    for _ in 0..3 {
        assert!(clearance::post_form_async(SLOW, "a=b").await.is_none());
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/cron/cloudflare", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, crab_cloudflare::router())
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let status: Value = client
        .get(format!("{base}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pause = &status["backoff"][0];
    assert_eq!(pause["host"], "slow.test");
    assert_eq!(pause["timeoutStreak"], 3);
    assert_eq!(pause["windowRequests"], 3);
    assert_eq!(pause["level"], 0);
    assert!(cf::retry_at(SLOW).is_some());

    let cleared: Value = client
        .post(format!("{base}/backoff/clear?host=slow.test"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["ok"], true);
    assert!(cf::retry_at(SLOW).is_none());
    let recovered = "https://slow.test/page";
    assert_eq!(get(recovered).await.as_deref(), Some("page"));
    assert_eq!(
        solver.pages.lock().as_slice(),
        [SLOW, SLOW, SLOW, recovered]
    );
}

#[tokio::test]
async fn paused_hosts_do_not_wait_for_the_busy_solver() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let active = tokio::spawn(get(OTHER));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    for _ in 0..8 {
        backoff::note("slow.test", false);
    }

    timeout(Duration::from_secs(1), async {
        assert!(get(SLOW).await.is_none());
        assert!(clearance::post_form_async(SLOW, "a=b").await.is_none());
        recycle_session("slow.test").await;
    })
    .await
    .expect("an already paused host should not join the queue");
    solver.release.notify_one();
    assert!(active.await.unwrap().is_some());
    assert_eq!(solver.pages.lock().as_slice(), [OTHER]);
}

#[tokio::test]
async fn a_site_deadline_also_holds_back_queued_requests_and_warmup() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let active = tokio::spawn(get(OTHER));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    let url = "https://rate-limited.test/topic";
    let mut queued = Box::pin(get(url));
    assert!(futures::poll!(&mut queued).is_pending());
    let until = chrono::Utc::now() + chrono::Duration::minutes(20);
    cf::defer_site(url, until);
    let warmup = timeout(
        Duration::from_secs(2),
        crab_cloudflare::controller::warmup("https://rate-limited.test/tracker.php"),
    )
    .await
    .expect("warmup must not join the busy solver during Retry-After");
    assert_eq!(warmup.skipped, Some("waiting_for_real_request"));
    solver.release.notify_one();
    assert!(active.await.unwrap().is_some());
    assert!(queued.await.is_none());
    assert_eq!(solver.pages.lock().as_slice(), [OTHER]);
}

#[tokio::test]
async fn queued_warmup_yields_when_the_active_request_times_out() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let active = tokio::spawn(clearance::post_form_async(SLOW, "a=b"));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    let mut warmup = Box::pin(crab_cloudflare::controller::warmup(
        "https://slow.test/tracker.php",
    ));
    assert!(futures::poll!(&mut warmup).is_pending());
    solver.release.notify_one();
    assert!(active.await.unwrap().is_none());
    assert!(!warmup.await.ok);
    assert_eq!(solver.pages.lock().as_slice(), [SLOW]);
}

#[tokio::test]
async fn a_cancelled_session_setup_never_starts_the_page() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let setup = tokio::spawn(get("https://setup.test/page"));
    timeout(Duration::from_secs(3), solver.creating.notified())
        .await
        .unwrap();
    setup.abort();
    assert!(setup.await.unwrap_err().is_cancelled());
    solver.created.notify_one();
    solver.release.notify_one();
    assert!(get(OTHER).await.is_some());
    assert_eq!(solver.pages.lock().as_slice(), [OTHER]);
}

#[tokio::test]
async fn a_pause_from_another_solver_during_setup_prevents_sending_the_page() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let setup = tokio::spawn(get("https://setup.test/page"));
    timeout(Duration::from_secs(3), solver.creating.notified())
        .await
        .unwrap();
    for _ in 0..8 {
        backoff::note("setup.test", false);
    }
    solver.created.notify_one();
    solver.release.notify_one();
    assert!(setup.await.unwrap().is_none());
    assert!(solver.pages.lock().is_empty());
}

#[tokio::test]
async fn a_cancelled_post_is_not_submitted_again_after_a_session_error() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let url = "https://login.test/crash";
    let login = tokio::spawn(clearance::post_form_async(url, "a=b"));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    login.abort();
    assert!(login.await.unwrap_err().is_cancelled());
    solver.release.notify_one();
    assert!(get(OTHER).await.is_some());
    assert_eq!(solver.pages.lock().as_slice(), [url, OTHER]);
}

#[tokio::test]
async fn cancelled_get_at_timeout_limit_leaves_cleanup_to_the_idle_worker() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let mut config = (*crab_core::conf()).clone();
    config.flaresolverr.recycleAfterTimeouts = 1;
    set_current(config);
    let url = "https://abandoned.test/timeout";
    let request = tokio::spawn(get(url));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    solver.release.notify_one();

    // The next host takes the solver gate only after the cancelled GET settles.
    assert_eq!(get(OTHER).await.as_deref(), Some("page"));
    let session = clearance::sessions_snapshot()
        .into_iter()
        .find(|s| s["host"] == "abandoned.test")
        .unwrap();
    assert_eq!(session["consecutiveTimeouts"], 1);
    assert_eq!(session["alive"], false);
    assert_eq!(session["cleanupPending"], true);
    assert_eq!(solver.sessions.lock().len(), 2);

    clearance::close_if_idle().await;
    assert_eq!(solver.sessions.lock().as_slice(), ["crabindex-other_test"]);
    assert_eq!(solver.pages.lock().as_slice(), [url, OTHER]);
}

#[tokio::test]
async fn waiting_peer_gets_a_turn_before_a_timeout_retry() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let slow = tokio::spawn(get(SLOW));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    let mut other = Box::pin(get(OTHER));
    assert!(futures::poll!(&mut other).is_pending());
    solver.release.notify_one();

    assert_eq!(other.await.as_deref(), Some("page"));
    assert!(slow.await.unwrap().is_none());
    assert_eq!(solver.pages.lock().as_slice(), [SLOW, OTHER, SLOW]);
}

#[tokio::test]
async fn dropped_waiters_never_send_commands_and_an_inflight_request_does_not_retry() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let slow = tokio::spawn(get(SLOW));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    {
        let mut get = Box::pin(get("https://dropped.test/get"));
        let mut post = Box::pin(clearance::post_form_async(
            "https://dropped.test/login",
            "a=b",
        ));
        let mut recycle = Box::pin(recycle_session("dropped.test"));
        assert!(futures::poll!(&mut get).is_pending());
        assert!(futures::poll!(&mut post).is_pending());
        assert!(futures::poll!(&mut recycle).is_pending());
        tokio::task::yield_now().await;
    }
    slow.abort();
    assert!(slow.await.unwrap_err().is_cancelled());
    let mut other = Box::pin(get(OTHER));
    assert!(futures::poll!(&mut other).is_pending());
    solver.release.notify_one();

    assert_eq!(other.await.as_deref(), Some("page"));
    assert_eq!(solver.pages.lock().as_slice(), [SLOW, OTHER]);
    assert!(!clearance::sessions_snapshot()
        .iter()
        .any(|s| s["host"] == "dropped.test"));
}

#[tokio::test]
async fn cancelling_a_tracker_request_stops_waiting_for_the_solver() {
    let _serial = SERIAL.lock().await;
    let solver = start().await;
    let active = tokio::spawn(get(OTHER));
    timeout(Duration::from_secs(3), solver.started.notified())
        .await
        .unwrap();
    cf::mark_guarded("cancelled.test");
    let token = CancellationToken::new();
    let req = Req::new().cancel(&token);
    let mut waiting = Box::pin(http::get("https://cancelled.test/a", &req));
    assert!(futures::poll!(&mut waiting).is_pending());
    token.cancel();
    let result = timeout(Duration::from_secs(1), waiting).await;
    solver.release.notify_one();

    assert!(result.unwrap().is_none());
    assert!(active.await.unwrap().is_some());
    assert_eq!(get(OTHER).await.as_deref(), Some("page"));
    assert_eq!(solver.pages.lock().as_slice(), [OTHER, OTHER]);
}
