// SPDX-License-Identifier: AGPL-3.0-or-later

//! Exercise the real Kinozal login checker, the HTTP client, and the solver
//! queue against a loopback site. All form values here are test data.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{AppendHeaders, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use crab_cloudflare::{backoff, stats};
use crab_core::config::{set_current, AppOptions};
use crab_core::net::{cf, http, Req};
use crab_core::trackers::{self, login_status, ParseAllStarter};
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

const FORM: &str = r#"<form action="/takelogin.php">
    <input name="username"><input name="password" type="password"></form>"#;
const AUTHENTICATED: &str = "<title>Кинозал</title><a>Выход</a>Нет активных раздач";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ready,
    Redirect,
    ExpiredSession,
    UnavailableListing,
    ConcurrentRenewal,
    Rejected,
    Paused,
    RateLimited,
    BrowsePaused,
    BrowserPaused,
    WrongPage,
    OtherOrigin,
    MissingOrigin,
    Timeout,
    SubmitTimeout,
    FirstCheckTimeout,
    FirstListingTimeout,
    Wait,
    Cookie,
}

struct Site {
    mode: Mode,
    requests: Mutex<Vec<&'static str>>,
    started: Notify,
    release: Notify,
}

async fn direct(State(site): State<Arc<Site>>) -> Response {
    site.requests.lock().push("direct");
    match site.mode {
        Mode::Redirect
        | Mode::ExpiredSession
        | Mode::UnavailableListing
        | Mode::ConcurrentRenewal => (
            StatusCode::FOUND,
            AppendHeaders([
                ("location", "/browse.php"),
                ("set-cookie", "uid=1; path=/"),
                ("set-cookie", "pass=test; path=/"),
            ]),
        )
            .into_response(),
        Mode::Rejected => StatusCode::FORBIDDEN.into_response(),
        Mode::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            [("cf-mitigated", "challenge")],
        )
            .into_response(),
        Mode::Paused => (
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", "3600"), ("cf-mitigated", "challenge")],
        )
            .into_response(),
        _ => (StatusCode::FORBIDDEN, [("cf-mitigated", "challenge")]).into_response(),
    }
}

async fn browse(State(site): State<Arc<Site>>, headers: HeaderMap) -> Response {
    let browse_number = {
        let mut requests = site.requests.lock();
        requests.push("browse");
        requests
            .iter()
            .filter(|&&request| request == "browse")
            .count()
    };
    if site.mode == Mode::BrowsePaused {
        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")]).into_response();
    }
    if browse_number == 1 && site.mode == Mode::UnavailableListing {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Service temporarily unavailable",
        )
            .into_response();
    }
    if browse_number == 1 && site.mode == Mode::ExpiredSession {
        return FORM.into_response();
    }
    if site.mode == Mode::ConcurrentRenewal && browse_number <= 2 {
        if browse_number == 1 {
            site.started.notify_one();
            site.release.notified().await;
        }
        return FORM.into_response();
    }
    let valid = headers
        .get("cookie")
        .is_some_and(|c| c == "uid=1; pass=test;");
    crab_core::net::cp1251()
        .encode(if valid { AUTHENTICATED } else { FORM })
        .0
        .into_owned()
        .into_response()
}

async fn solver(State(site): State<Arc<Site>>, Json(cmd): Json<Value>) -> Json<Value> {
    let url = cmd["url"].as_str().unwrap_or_default();
    let mut solution = json!({"status": 200, "url": url});
    match cmd["cmd"].as_str().unwrap() {
        "sessions.list" => return Json(json!({"status": "ok", "sessions": []})),
        "request.get" if url.ends_with("/login.php") => {
            site.requests.lock().push("check");
            assert!(cmd.get("postData").is_none());
            assert!(cmd.get("cookies").is_none());
            assert!(!cmd.to_string().contains("fixture-password"));
            if site.mode == Mode::BrowserPaused {
                return Json(json!({
                    "status": "ok",
                    "solution": {
                        "status": 503,
                        "headers": {"Retry-After": "7200"},
                        "response": FORM
                    }
                }));
            }
            if site.mode == Mode::Timeout
                || (site.mode == Mode::FirstCheckTimeout && site.requests.lock().len() == 1)
            {
                return Json(json!({
                    "status": "error",
                    "message": "Error solving the challenge. Timeout after 300.0 seconds."
                }));
            }
            if site.mode == Mode::Wait {
                site.started.notify_one();
                site.release.notified().await;
            }
            if site.mode == Mode::OtherOrigin {
                solution["url"] = json!("https://other.invalid/login.php");
            }
            if site.mode == Mode::MissingOrigin {
                solution["url"] = Value::Null;
            }
            solution["response"] = json!(if site.mode == Mode::WrongPage {
                r#"<input name="username"><form><input name="password"></form>"#
            } else {
                FORM
            });
        }
        "request.post" => {
            site.requests.lock().push("submit");
            assert!(url.ends_with("/takelogin.php"));
            assert!(cmd["postData"]
                .as_str()
                .unwrap()
                .contains("password=fixture-password"));
            if site.mode == Mode::SubmitTimeout {
                return Json(json!({
                    "status": "error",
                    "message": "Error solving the challenge. Timeout after 300.0 seconds."
                }));
            }
            solution["response"] = json!(AUTHENTICATED);
            solution["cookies"] = json!([
                {"name": "uid", "value": "1"},
                {"name": "pass", "value": "test"}
            ]);
        }
        "request.get" => {
            let mut requests = site.requests.lock();
            let first_listing = !requests.contains(&"listing");
            requests.push("listing");
            assert!(url.contains("/browse.php?"));
            assert_eq!(cmd["cookies"].as_array().unwrap().len(), 2);
            if site.mode == Mode::FirstListingTimeout && first_listing {
                return Json(json!({
                    "status": "error",
                    "message": "Error solving the challenge. Timeout after 300.0 seconds."
                }));
            }
            solution["response"] = json!(AUTHENTICATED);
        }
        _ => return Json(json!({"status": "ok"})),
    }
    Json(json!({"status": "ok", "solution": solution}))
}

async fn start(mode: Mode) -> Arc<Site> {
    let site = Arc::new(Site {
        mode,
        requests: Mutex::new(Vec::new()),
        started: Notify::new(),
        release: Notify::new(),
    });
    let server = Router::new()
        .route("/v1", post(solver))
        .route("/takelogin.php", post(direct))
        .route("/limited", get(direct))
        .route("/browse.php", get(browse))
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

    let mut config = AppOptions {
        logParsers: false,
        ..AppOptions::default()
    };
    config.Kinozal.host = host.clone();
    config.Kinozal.reqMinute = -1;
    config.Kinozal.login.u = Some("fixture".into());
    config.Kinozal.login.p = Some("fixture-password".into());
    config.flaresolverr.url = format!("{host}/v1");
    config.cffetch.enable = false;
    set_current(config);
    crab_cloudflare::init();
    backoff::reset();
    stats::reset();
    cf::unguard("127.0.0.1");
    site
}

async fn browser_login(host: &str) -> Result<cf::BrowserPost, cf::BrowserError> {
    let page = cf::LoginPage {
        url: format!("https://{host}/login.php"),
        accepts: |body| body == FORM,
    };
    cf::login(
        page,
        &format!("https://{host}/takelogin.php"),
        "username=fixture&password=fixture-password",
    )
    .await
}

fn browser_session(host: &str) -> Value {
    crab_cloudflare::clearance::sessions_snapshot()
        .into_iter()
        .find(|session| session["host"] == host)
        .unwrap()
}

#[tokio::test]
async fn login_timeouts_release_the_session_without_replaying_or_bypassing_backoff() {
    let _guard = SERIAL.lock().await;
    for (mode, host) in [
        (Mode::Timeout, "check-timeout.test"),
        (Mode::SubmitTimeout, "submit-timeout.test"),
    ] {
        let site = start(mode).await;
        for n in 1..=3 {
            assert!(matches!(
                browser_login(host).await,
                Err(cf::BrowserError::ChallengeTimeout)
            ));
            let session = browser_session(host);
            if n < 3 {
                assert_eq!(session["consecutiveTimeouts"], n);
                assert_eq!(session["alive"], true);
            } else {
                assert_eq!(session["alive"], false);
                assert_eq!(session["cleanupPending"], false);
            }
        }
        assert_eq!(stats::hosts()[0].sessions_recycled, 1);
        assert_eq!(backoff::active()[0].timeout_streak, 3);
        assert!(matches!(
            browser_login(host).await,
            Err(cf::BrowserError::Paused)
        ));
        let commands = if mode == Mode::Timeout {
            vec!["check"]
        } else {
            vec!["check", "submit"]
        };
        assert_eq!(*site.requests.lock(), commands.repeat(3));
    }
}

#[tokio::test]
async fn a_completed_browser_login_resets_the_session_timeout_count() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::FirstCheckTimeout).await;
    let host = "login-recovered.test";
    assert!(matches!(
        browser_login(host).await,
        Err(cf::BrowserError::ChallengeTimeout)
    ));
    assert_eq!(browser_session(host)["consecutiveTimeouts"], 1);
    browser_login(host).await.unwrap();
    assert_eq!(browser_session(host)["consecutiveTimeouts"], 0);
    assert_eq!(*site.requests.lock(), ["check", "check", "submit"]);
}

#[tokio::test]
async fn a_new_session_uses_its_own_timeout_limit_without_resetting_host_backoff() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Timeout).await;
    let mut config = (*crab_core::conf()).clone();
    config.flaresolverr.recycleAfterTimeouts = 2;
    set_current(config);
    let host = "custom-limit.test";
    for _ in 0..3 {
        assert!(matches!(
            browser_login(host).await,
            Err(cf::BrowserError::ChallengeTimeout)
        ));
    }
    let stats = &stats::hosts()[0];
    assert_eq!(stats.sessions_recycled, 1);
    assert_eq!(stats.sessions_created, 2);
    assert_eq!(browser_session(host)["consecutiveTimeouts"], 1);
    assert_eq!(backoff::active()[0].timeout_streak, 3);
    assert_eq!(*site.requests.lock(), ["check", "check", "check"]);
}

#[tokio::test]
async fn archive_waits_for_login_cooldown_unless_a_cookie_is_available() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Timeout).await;
    assert!(kinozal::login_checker()().await.is_err());
    assert!(backoff::active().is_empty());
    let until = kinozal::Starter.archive_retry_at().unwrap();
    assert!(until > chrono::Utc::now() + chrono::TimeDelta::minutes(4));
    assert_eq!(kinozal::parse_all_task(), "paused");
    assert_eq!(kinozal::parse_latest(1).await, "paused");
    assert_eq!(kinozal::update_tasks_parse().await, "paused");
    assert!(trackers::get_active_jobs().is_empty());

    let mut config = (*crab_core::conf()).clone();
    config.Kinozal.cookie = Some("uid=1; pass=test;".into());
    set_current(config);
    assert!(kinozal::Starter.archive_retry_at().is_none());
    assert_eq!(*site.requests.lock(), ["direct", "check"]);
}

#[tokio::test]
async fn a_panel_check_during_browser_backoff_keeps_the_verification_warning() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Timeout).await;
    login_status::register_checker("kinozal", kinozal::login_checker());
    for _ in 0..2 {
        assert!(matches!(
            browser_login("127.0.0.1").await,
            Err(cf::BrowserError::ChallengeTimeout)
        ));
    }
    let check = || login_status::check("kinozal");
    assert!(check().await.unwrap().is_err());
    assert!(login_status::get("kinozal").unwrap().verification_pending);
    let reason = check().await.unwrap().unwrap_err();
    assert!(reason.contains("source paused until"), "{reason}");
    assert!(login_status::get("kinozal").unwrap().verification_pending);
    assert_eq!(
        kinozal::Starter.archive_retry_at(),
        Some(backoff::active()[0].until)
    );
    assert_eq!(kinozal::parse_all_task(), "paused");
    assert!(trackers::get_active_jobs().is_empty());
    assert_eq!(*site.requests.lock(), ["check", "check", "direct", "check"]);
}

#[tokio::test]
async fn a_scheduled_listing_clears_a_challenge_warning_using_the_original_cookie() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::FirstListingTimeout).await;
    let mut config = (*crab_core::conf()).clone();
    config.flaresolverr.browserTimeoutRetries = 0;
    set_current(config);
    kinozal::login_checker()().await.unwrap();
    assert!(kinozal::login_checker()().await.is_err());
    assert!(login_status::get("kinozal").unwrap().verification_pending);
    let result = kinozal::parse(1).await;
    assert_eq!(result.lines().count(), 25);
    let status = login_status::get("kinozal").unwrap();
    assert!(status.ok);
    assert!(!status.verification_pending);
    let requests = site.requests.lock();
    assert_eq!(requests.len(), 29);
    assert!(requests[3..].iter().all(|&request| request == "listing"));
}

#[tokio::test]
async fn login_checks_the_page_before_submitting_and_reuses_the_session() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Ready).await;
    kinozal::login_checker()().await.unwrap();
    assert_eq!(*site.requests.lock(), ["direct", "check", "submit"]);
    assert!(login_status::get("kinozal").unwrap().ok);
    let result = kinozal::parse(1).await;
    assert_eq!(result.lines().count(), 25);
    assert!(!result.contains("False"));
    let requests = site.requests.lock();
    assert_eq!(requests.len(), 28);
    assert!(requests[3..].iter().all(|&request| request == "listing"));
}

#[tokio::test]
async fn redirect_cookies_work_without_a_second_login_or_a_browser() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Redirect).await;
    kinozal::login_checker()().await.unwrap();
    assert_eq!(*site.requests.lock(), ["direct"]);
    let result = kinozal::parse(1).await;
    assert_eq!(result.lines().count(), 25);
    assert!(!result.contains("False"));
    let requests = site.requests.lock();
    assert_eq!(requests.len(), 26);
    assert!(requests[1..].iter().all(|&request| request == "browse"));
}

#[tokio::test]
async fn panel_checks_a_live_session_without_resubmitting_the_password() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Redirect).await;
    kinozal::login_checker()().await.unwrap();
    kinozal::login_checker()().await.unwrap();
    assert_eq!(*site.requests.lock(), ["direct", "browse"]);
}

#[tokio::test]
async fn a_failed_panel_probe_keeps_the_session_for_the_next_check() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::UnavailableListing).await;
    kinozal::login_checker()().await.unwrap();
    assert!(kinozal::login_checker()().await.is_err());
    kinozal::login_checker()().await.unwrap();
    assert_eq!(*site.requests.lock(), ["direct", "browse", "browse"]);
}

#[tokio::test]
async fn the_panel_renews_a_session_only_after_the_site_returns_the_login_form() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::ExpiredSession).await;
    kinozal::login_checker()().await.unwrap();
    kinozal::login_checker()().await.unwrap();
    kinozal::login_checker()().await.unwrap();
    assert_eq!(
        *site.requests.lock(),
        ["direct", "browse", "direct", "browse"]
    );
}

#[tokio::test]
async fn editing_the_password_invalidates_the_session_but_other_settings_do_not() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Redirect).await;
    kinozal::login_checker()().await.unwrap();
    let mut config = (*crab_core::conf()).clone();
    config.Kinozal.log = !config.Kinozal.log;
    set_current(config.clone());
    kinozal::login_checker()().await.unwrap();
    config.Kinozal.login.p = Some("replacement-fixture-password".into());
    set_current(config);
    kinozal::login_checker()().await.unwrap();
    assert_eq!(*site.requests.lock(), ["direct", "browse", "direct"]);
}

#[tokio::test]
async fn a_delayed_login_check_cannot_overwrite_the_status_of_a_new_site() {
    let _guard = SERIAL.lock().await;
    let first = start(Mode::ConcurrentRenewal).await;
    login_status::register_checker("kinozal", kinozal::login_checker());
    assert_eq!(login_status::check("kinozal").await, Some(Ok(())));
    assert!(login_status::get("kinozal").unwrap().ok);

    let pending = tokio::spawn(login_status::check("kinozal"));
    tokio::time::timeout(std::time::Duration::from_secs(3), first.started.notified())
        .await
        .unwrap();
    let second = start(Mode::Redirect).await;
    assert!(login_status::get("kinozal").is_none());
    first.release.notify_one();
    assert!(pending.await.unwrap().unwrap().is_err());
    assert!(login_status::get("kinozal").is_none());
    assert_eq!(login_status::check("kinozal").await, Some(Ok(())));
    assert!(login_status::get("kinozal").unwrap().ok);
    assert_eq!(*first.requests.lock(), ["direct", "browse"]);
    assert_eq!(*second.requests.lock(), ["direct"]);
}

#[tokio::test]
async fn a_delayed_login_form_cannot_trigger_a_login_for_a_different_account() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::ConcurrentRenewal).await;
    kinozal::login_checker()().await.unwrap();
    let panel = tokio::spawn(kinozal::login_checker()());
    tokio::time::timeout(std::time::Duration::from_secs(3), site.started.notified())
        .await
        .unwrap();
    let mut config = (*crab_core::conf()).clone();
    config.Kinozal.login.u = Some("new-account".into());
    set_current(config);
    site.release.notify_one();
    assert!(panel.await.unwrap().is_err());
    assert_eq!(*site.requests.lock(), ["direct", "browse"]);
    kinozal::login_checker()().await.unwrap();
    assert_eq!(*site.requests.lock(), ["direct", "browse", "direct"]);
}

#[tokio::test]
async fn a_delayed_panel_response_cannot_drop_a_session_renewed_by_cron() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::ConcurrentRenewal).await;
    kinozal::login_checker()().await.unwrap();
    let panel = tokio::spawn(kinozal::login_checker()());
    tokio::time::timeout(std::time::Duration::from_secs(3), site.started.notified())
        .await
        .unwrap();
    let result = kinozal::parse(1).await;
    site.release.notify_one();
    panel.await.unwrap().unwrap();
    assert_eq!(result.lines().count(), 25);
    let requests = site.requests.lock();
    let logins = requests
        .iter()
        .filter(|&&request| request == "direct")
        .count();
    assert_eq!(logins, 2, "{requests:?}");
}

#[tokio::test]
async fn unavailable_pages_do_not_receive_a_form_or_report_a_bad_password() {
    let _guard = SERIAL.lock().await;
    for (mode, reason) in [
        (Mode::Timeout, "challenge timed out"),
        (Mode::WrongPage, "unexpected login page"),
        (Mode::OtherOrigin, "unexpected login page"),
        (Mode::MissingOrigin, "unexpected login page"),
    ] {
        let site = start(mode).await;
        let error = kinozal::login_checker()().await.unwrap_err();
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("password"));
        let status = login_status::get("kinozal").unwrap();
        assert_eq!(status.error, error);
        assert_eq!(status.verification_pending, mode == Mode::Timeout);
        assert!(kinozal::login_checker()().await.is_err());
        assert_eq!(*site.requests.lock(), ["direct", "check"]);
        assert_eq!(stats::hosts()[0].browser_failed, 1);
    }
}

#[tokio::test]
async fn explicit_refusals_do_not_trigger_a_browser_retry() {
    let _guard = SERIAL.lock().await;
    for mode in [Mode::Rejected, Mode::Paused, Mode::RateLimited] {
        let site = start(mode).await;
        assert!(kinozal::login_checker()().await.is_err());
        assert!(kinozal::login_checker()().await.is_err());
        assert_eq!(*site.requests.lock(), ["direct"]);
        if mode == Mode::Paused {
            let url = format!("{}/limited", crab_core::conf().Kinozal.host);
            let (body, response) = http::base_get(&url, &Req::new()).await;
            assert!(body.is_none());
            assert_eq!(response.status, 503);
            assert_eq!(response.header("retry-after").as_deref(), Some("3600"));
            assert_eq!(*site.requests.lock(), ["direct", "direct"]);
        }
    }
}

#[tokio::test]
async fn cancelling_the_page_check_leaves_the_form_unsent() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Wait).await;
    let check = tokio::spawn(kinozal::login_checker()());
    tokio::time::timeout(std::time::Duration::from_secs(3), site.started.notified())
        .await
        .unwrap();
    let cron = tokio::time::timeout(std::time::Duration::from_secs(1), kinozal::parse(0))
        .await
        .expect("a running panel login should not block cron");
    assert_eq!(cron, trackers::WORK_RESULT);
    assert_eq!(*site.requests.lock(), ["direct", "check"]);
    check.abort();
    assert!(check.await.unwrap_err().is_cancelled());
    site.release.notify_one();
    // Wait for the in-flight GET under the solver lock to finish.
    let response = crab_cloudflare::fetch_async(
        "https://other.invalid/browse.php?test=1",
        Some("uid=1; pass=test;"),
        None,
        &[],
    )
    .await;
    assert!(response.is_some());
    assert_eq!(*site.requests.lock(), ["direct", "check", "listing"]);
}

#[tokio::test]
async fn the_panel_verifies_a_configured_cookie_without_submitting_credentials() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::Cookie).await;
    let mut config = (*crab_core::conf()).clone();
    config.Kinozal.cookie = Some("uid=1; pass=stale;".into());
    set_current(config.clone());
    let error = kinozal::login_checker()().await.unwrap_err();
    assert!(error.contains("cookie rejected"));
    let log = kinozal::parse(1).await;
    assert!(log.contains("cookie rejected"), "{log}");
    assert!(!login_status::get("kinozal").unwrap().ok);
    config.Kinozal.cookie = Some("uid=1; pass=test;".into());
    set_current(config);
    kinozal::login_checker()().await.unwrap();
    assert!(login_status::get("kinozal").unwrap().ok);
    assert_eq!(*site.requests.lock(), ["browse", "browse", "browse"]);
}

#[tokio::test]
async fn the_browser_login_respects_the_site_deadline_before_posting() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::BrowserPaused).await;
    let error = kinozal::login_checker()().await.unwrap_err();
    assert!(error.contains("HTTP 503, source paused until"), "{error}");
    let log = kinozal::parse(1).await;
    assert!(log.contains("source paused until"), "{log}");
    assert_eq!(*site.requests.lock(), ["direct", "check"]);
}

#[tokio::test]
async fn site_retry_after_covers_the_panel_and_scheduled_jobs_with_a_static_cookie() {
    let _guard = SERIAL.lock().await;
    let site = start(Mode::BrowsePaused).await;
    let mut config = (*crab_core::conf()).clone();
    config.Kinozal.cookie = Some("uid=1; pass=test;".into());
    set_current(config);
    let error = kinozal::login_checker()().await.unwrap_err();
    assert!(error.contains("HTTP 429"), "{error}");
    let log = kinozal::parse(1).await;
    assert!(log.contains("source paused"), "{log}");
    assert!(kinozal::login_checker()()
        .await
        .unwrap_err()
        .contains("source paused"));
    assert_eq!(kinozal::update_tasks_parse().await, "paused");
    assert_eq!(kinozal::parse_all_task(), "paused");
    assert!(trackers::get_active_jobs().is_empty());
    assert_eq!(*site.requests.lock(), ["browse"]);
}
