// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Fetch flow against local mock FlareSolverr / cffetch servers.

use axum::routing::post;
use axum::{Json, Router};
use crab_cloudflare::{cffetch, fetch_async};
use crab_core::config::{set_current, AppOptions};
use once_cell::sync::Lazy;
use parking_lot::Mutex as PMutex;
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq)]
enum FsMode {
    Ok,
    TopicMissing,
    Limited,
    OkWithCookies,
    BrowserTimeout,
    Challenge,
    PostChallenge,
    PostDenied,
    PostError,
    /// `request.post` answers "tab crashed" until the session is destroyed and re-created.
    PostTabCrashed,
}

#[derive(Clone, Copy, PartialEq)]
enum CfMode {
    Page,
    Limited,
    Error,
    Mitigated,
}

struct Mock {
    fs: FsMode,
    cf: CfMode,
    fs_calls: Vec<String>,
    cf_calls: Vec<Value>,
    /// Sessions whose crashed tab was dropped by `sessions.destroy` (PostTabCrashed mode).
    recreated: Vec<String>,
}

static MOCK: Lazy<PMutex<Mock>> = Lazy::new(|| {
    PMutex::new(Mock {
        fs: FsMode::Ok,
        cf: CfMode::Error,
        fs_calls: vec![],
        cf_calls: vec![],
        recreated: vec![],
    })
});
static SERIAL: Lazy<tokio::sync::Mutex<()>> = Lazy::new(|| tokio::sync::Mutex::new(()));

async fn fs_handler(Json(v): Json<Value>) -> Json<Value> {
    let cmd = v["cmd"].as_str().unwrap_or_default().to_string();
    let session = v["session"].as_str().unwrap_or_default().to_string();
    if cmd == "sessions.list" {
        return Json(json!({"status": "ok", "sessions": []}));
    }
    let (mode, recreated) = {
        let mut m = MOCK.lock();
        m.fs_calls.push(format!("{cmd}:{session}"));
        if cmd == "sessions.destroy" {
            m.recreated.push(session.clone());
        }
        (m.fs, m.recreated.contains(&session))
    };
    if cmd == "request.post" {
        let error = match mode {
            FsMode::PostChallenge => Some(json!({
                "status": "ok",
                "solution": {
                    "status": 200,
                    "response": "<title>Just a moment...</title>",
                    "cookies": [{"name": "uid", "value": "stale"}]
                }
            })),
            FsMode::PostDenied => Some(json!({
                "status": "ok",
                "solution": {"status": 403, "response": "Access denied"}
            })),
            FsMode::PostError => Some(json!({
                "status": "error",
                "message": "Timeout after 300 seconds, postData: password=must-not-leak"
            })),
            _ => None,
        };
        if let Some(error) = error {
            return Json(error);
        }
        return Json(if mode == FsMode::PostTabCrashed && !recreated {
            json!({"status":"error","message":"Error: Error solving the challenge. Message: tab crashed\n  (Session info: chrome=152.0.7977.82)"})
        } else {
            json!({"status":"ok","solution":{"status":200,"response":"<html>logged in</html>",
                "cookies":[{"name":"PHPSESSID","value":"s1"}]}})
        });
    }
    if cmd != "request.get" {
        return Json(json!({"status": "ok", "message": ""}));
    }
    Json(match mode {
        FsMode::TopicMissing => json!({
            "status":"ok", "solution":{"status":404, "response":"Gone"}
        }),
        FsMode::Limited => json!({
            "status":"ok", "solution":{
                "status":503, "headers":{"Retry-After":"1200"}, "response":"Busy"
            }
        }),
        FsMode::Ok | FsMode::PostChallenge | FsMode::PostDenied | FsMode::PostError => {
            json!({"status":"ok","solution":{
                "status":200, "url":v["url"], "response":"<html>browser page</html>", "cookies":[]
            }})
        }
        FsMode::OkWithCookies => {
            json!({"status":"ok","solution":{"status":200,"response":"<html>browser page</html>",
            "cookies":[{"name":"cf_clearance","value":"xyz"},{"name":"","value":"skip"}],"userAgent":"UA-FS"}})
        }
        FsMode::BrowserTimeout => {
            let message = format!(
                "Error solving the challenge. Timeout after 60.0 seconds. must-not-leak {}",
                v["cookies"]
            );
            json!({"status":"error","message":message})
        }
        FsMode::Challenge => {
            json!({"status":"ok","solution":{"status":200,"response":"<title>Just a moment...</title>"}})
        }
        FsMode::PostTabCrashed => {
            json!({"status":"ok","solution":{"status":200,"response":"<html>browser page</html>","cookies":[]}})
        }
    })
}

async fn cf_handler(Json(v): Json<Value>) -> Json<Value> {
    let mode = {
        let mut m = MOCK.lock();
        m.cf_calls.push(v.clone());
        m.cf
    };
    Json(match mode {
        CfMode::Page => json!({"status":200,"body":"<html>fast page</html>","cfMitigated":false}),
        CfMode::Limited => json!({
            "status":429, "body":"Busy", "cfMitigated":true, "retryAfter":"3600"
        }),
        CfMode::Error => json!({"status":0,"error":"boom"}),
        CfMode::Mitigated => json!({"status":403,"body":"","cfMitigated":true}),
    })
}

async fn start() -> (String, String) {
    let app = Router::new()
        .route("/v1", post(fs_handler))
        .route("/fetch", post(cf_handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), format!("http://{addr}/fetch"))
}

fn configure(fs_url: &str, cf_url: &str, cffetch_enabled: bool, crawl_url: &str) {
    let mut c = AppOptions::default();
    c.flaresolverr.enable = true;
    c.flaresolverr.url = fs_url.into();
    c.flaresolverr.crawlUrl = crawl_url.into();
    c.flaresolverr.browserTimeoutRetries = 0;
    c.flaresolverr.recycleAfterTimeouts = 2;
    c.flaresolverr.sessionIdleMinutes = 0;
    c.cffetch.enable = cffetch_enabled;
    c.cffetch.url = cf_url.into();
    set_current(c);
    cffetch::reset();
    let mut m = MOCK.lock();
    m.fs_calls.clear();
    m.cf_calls.clear();
    m.recreated.clear();
}

fn set_modes(fs: FsMode, cf: CfMode) {
    let mut m = MOCK.lock();
    m.fs = fs;
    m.cf = cf;
}

fn fs_calls() -> Vec<String> {
    MOCK.lock().fs_calls.clone()
}

#[tokio::test]
async fn browser_session_is_created_once_and_reused() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::Ok, CfMode::Error);

    assert_eq!(
        fetch_async("https://one.test/a", Some("uid=1"), None, &[])
            .await
            .as_deref(),
        Some("<html>browser page</html>")
    );
    assert_eq!(
        fetch_async("https://one.test/b", None, None, &[])
            .await
            .as_deref(),
        Some("<html>browser page</html>")
    );
    assert_eq!(
        fs_calls(),
        vec![
            "sessions.create:crabindex-one_test",
            "request.get:crabindex-one_test",
            "request.get:crabindex-one_test"
        ]
    );
}

#[tokio::test]
async fn fast_path_serves_page_with_forwarded_headers() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, true, "");
    set_modes(FsMode::Ok, CfMode::Page);

    let hdrs = vec![
        ("Accept".to_string(), "text/html".to_string()),
        ("x-requested-with".to_string(), "XMLHttpRequest".to_string()),
        ("X-Requested-With".to_string(), "ignored".to_string()),
        ("Cookie".to_string(), "no".to_string()),
    ];
    let got = fetch_async(
        "https://fast.test/a",
        Some("uid=1"),
        Some("https://ref/"),
        &hdrs,
    )
    .await;
    assert_eq!(got.as_deref(), Some("<html>fast page</html>"));
    assert!(fs_calls().is_empty());
    let call = MOCK.lock().cf_calls[0].clone();
    assert_eq!(call["cookies"], "uid=1");
    assert_eq!(
        call["headers"],
        json!({
            "Referer": "https://ref/",
            "Accept": "text/html",
            "X-Requested-With": "XMLHttpRequest"
        })
    );
    assert_eq!(call["impersonate"], "chrome136");
}

#[tokio::test]
async fn a_browser_pause_still_allows_the_fast_path() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, true, "");
    set_modes(FsMode::Ok, CfMode::Page);
    for _ in 0..8 {
        crab_cloudflare::backoff::note("paused.test", false);
    }
    let page = fetch_async("https://paused.test/", None, None, &[]).await;
    assert_eq!(page.as_deref(), Some("<html>fast page</html>"));
    assert!(fs_calls().is_empty());
    assert!(crab_cloudflare::backoff::clear("paused.test"));
}

#[tokio::test]
async fn browser_cookies_are_validated_and_remembered() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, true, "");
    // cffetch down: fast path unavailable, validation treats "unreachable" as valid.
    set_modes(FsMode::OkWithCookies, CfMode::Error);

    assert!(fetch_async("https://jar.test/a", None, None, &[])
        .await
        .is_some());
    let c = cffetch::for_host("jar.test").expect("remembered");
    assert_eq!(c.cookies.as_deref(), Some("cf_clearance=xyz"));
    assert_eq!(c.user_agent.as_deref(), Some("UA-FS"));
}

#[tokio::test]
async fn mitigated_validation_blocks_fast_path() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, true, "");
    set_modes(FsMode::OkWithCookies, CfMode::Mitigated);

    assert!(fetch_async("https://blk.test/a", None, None, &[])
        .await
        .is_some());
    assert!(cffetch::for_host("blk.test").is_none());
    assert!(cffetch::fast_path_blocked("blk.test"));
}

#[tokio::test]
async fn browser_timeouts_recycle_session_after_threshold() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::BrowserTimeout, CfMode::Error);

    // 1st timeout (1/2): session kept.
    assert!(fetch_async("https://slow.test/a", None, None, &[])
        .await
        .is_none());
    assert_eq!(
        fs_calls(),
        vec![
            "sessions.create:crabindex-slow_test",
            "request.get:crabindex-slow_test"
        ]
    );

    // 2nd timeout (2/2): destroy + create + one more request.
    assert!(fetch_async("https://slow.test/a", None, None, &[])
        .await
        .is_none());
    assert_eq!(
        fs_calls()[2..],
        [
            "request.get:crabindex-slow_test",
            "sessions.destroy:crabindex-slow_test",
            "sessions.create:crabindex-slow_test",
            "request.get:crabindex-slow_test",
            "sessions.destroy:crabindex-slow_test"
        ]
    );
}

#[tokio::test]
async fn timeout_limit_takes_priority_over_remaining_same_session_retries() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    let mut config = (*crab_core::conf()).clone();
    config.flaresolverr.browserTimeoutRetries = 1;
    config.flaresolverr.recycleAfterTimeouts = 1;
    set_current(config);
    set_modes(FsMode::BrowserTimeout, CfMode::Error);

    assert!(fetch_async("https://limit.test/a", None, None, &[])
        .await
        .is_none());
    assert_eq!(
        fs_calls(),
        [
            "sessions.create:crabindex-limit_test",
            "request.get:crabindex-limit_test",
            "sessions.destroy:crabindex-limit_test",
            "sessions.create:crabindex-limit_test",
            "request.get:crabindex-limit_test",
            "sessions.destroy:crabindex-limit_test",
        ]
    );
}

#[tokio::test]
async fn a_missing_topic_interrupts_a_browser_timeout_streak() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    let url = "https://interrupted.test/a";
    for mode in [
        FsMode::BrowserTimeout,
        FsMode::TopicMissing,
        FsMode::BrowserTimeout,
    ] {
        set_modes(mode, CfMode::Error);
        assert!(fetch_async(url, None, None, &[]).await.is_none());
    }

    let session = crab_cloudflare::clearance::sessions_snapshot()
        .into_iter()
        .find(|s| s["host"] == "interrupted.test")
        .unwrap();
    assert_eq!(session["consecutiveTimeouts"], 1);
    assert_eq!(session["alive"], true);
    assert_eq!(fs_calls().len(), 4);
}

#[tokio::test]
async fn interstitial_solution_is_page_failure() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::Challenge, CfMode::Error);
    assert!(fetch_async("https://chl.test/a", None, None, &[])
        .await
        .is_none());
    // sessions.create + the request + 2 same-session retries (FlareSolverr keeps answering with
    // the interstitial), then the fetch fails.
    assert_eq!(fs_calls().len(), 5);
    assert!(
        fs_calls()[1..4]
            .iter()
            .all(|c| c == "request.get:crabindex-chl_test"),
        "{:?}",
        fs_calls()
    );
    assert_eq!(fs_calls()[4], "sessions.destroy:crabindex-chl_test");
}

#[tokio::test]
async fn login_rejects_unsolved_pages_and_does_not_log_form_values() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    let host = "rejected-login.test";
    for mode in [FsMode::PostChallenge, FsMode::PostDenied, FsMode::PostError] {
        set_modes(mode, CfMode::Error);
        assert!(crab_cloudflare::clearance::post_form_async(
            "https://rejected-login.test/login",
            "password=must-not-leak"
        )
        .await
        .is_none());
    }
    let stats = crab_cloudflare::stats::hosts()
        .into_iter()
        .find(|h| h.host == host)
        .unwrap();
    assert_eq!((stats.browser_ok, stats.browser_failed), (0, 3));
    assert_eq!(stats.browser_timeouts, 1);
    assert!(!stats.last_error.unwrap().contains("must-not-leak"));
}

#[tokio::test]
async fn guarded_requests_keep_topic_errors_and_rate_limits_separate_from_verification_failures() {
    use crab_core::net::{cf, http, Req};

    let _s = SERIAL.lock().await;
    let (fs, adapter) = start().await;
    crab_cloudflare::init();
    let url = "https://guarded-results.test/topic";
    for (mode, adapter_mode, status, retry) in [
        (FsMode::TopicMissing, CfMode::Error, 404, None),
        (FsMode::Limited, CfMode::Error, 503, Some("1200")),
        (FsMode::Ok, CfMode::Limited, 429, Some("3600")),
    ] {
        configure(&fs, &adapter, adapter_mode == CfMode::Limited, "");
        set_modes(mode, adapter_mode);
        cf::mark_guarded("guarded-results.test");
        let (body, response) = http::base_get(url, &Req::new()).await;
        assert!(body.is_none());
        assert_eq!(response.status, status);
        assert_eq!(response.header("retry-after").as_deref(), retry);
        assert!(!response.verification_failed);
        if adapter_mode == CfMode::Limited {
            assert!(fs_calls().is_empty());
        }
    }
}

#[tokio::test]
async fn deleted_topics_do_not_pause_the_whole_site() {
    let _s = SERIAL.lock().await;
    let (fs, adapter) = start().await;
    configure(&fs, &adapter, false, "");
    set_modes(FsMode::TopicMissing, CfMode::Error);
    for id in 0..8 {
        let url = format!("https://archive.test/topic/{id}");
        assert!(fetch_async(&url, None, None, &[]).await.is_none());
    }

    set_modes(FsMode::Ok, CfMode::Error);
    let body = fetch_async("https://archive.test/live", None, None, &[]).await;
    assert_eq!(body.as_deref(), Some("<html>browser page</html>"));
}

#[tokio::test]
async fn authenticated_get_errors_do_not_expose_cookie_values() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::BrowserTimeout, CfMode::Error);
    let body = fetch_async(
        "https://cookie.test/list",
        Some("pass=must-not-leak"),
        None,
        &[],
    )
    .await;
    assert!(body.is_none());
    let stats = crab_cloudflare::stats::hosts()
        .into_iter()
        .find(|h| h.host == "cookie.test")
        .unwrap();
    assert_eq!(stats.browser_timeouts, 1);
    assert!(!stats.last_error.unwrap().contains("must-not-leak"));
    // A login cookie can also be present inside the browser session alone.
    assert!(
        fetch_async("https://session-only.test/list", None, None, &[])
            .await
            .is_none()
    );
    let stats = crab_cloudflare::stats::hosts()
        .into_iter()
        .find(|h| h.host == "session-only.test")
        .unwrap();
    assert_eq!(
        stats.last_error.as_deref(),
        Some("site challenge timed out")
    );
}

#[tokio::test]
async fn opening_the_form_does_not_clear_consecutive_login_timeouts() {
    use crab_core::net::cf::{self, BrowserError, LoginPage};

    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    crab_cloudflare::init();
    set_modes(FsMode::PostError, CfMode::Error);
    let action = "https://login-timeouts.test/takelogin.php";
    for _ in 0..3 {
        let page = LoginPage {
            url: "https://login-timeouts.test/login.php".into(),
            accepts: |body| body.contains("browser page"),
        };
        let result = cf::login(page, action, "password=must-not-leak").await;
        assert_eq!(result.unwrap_err(), BrowserError::Timeout);
    }

    assert!(cf::retry_at(action).is_some());
    assert_eq!(
        fs_calls()
            .iter()
            .filter(|s| s.starts_with("request.post"))
            .count(),
        3
    );
}

#[tokio::test]
async fn warmup_yields_to_real_requests_after_a_timeout() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::BrowserTimeout, CfMode::Error);
    let page = "https://waiting.test/forum/viewforum.php";
    assert!(fetch_async(page, None, None, &[]).await.is_none());
    let calls = fs_calls();

    set_modes(FsMode::Ok, CfMode::Error);
    let search = "https://waiting.test/forum/tracker.php";
    assert!(!crab_cloudflare::controller::warmup(search).await.ok);
    assert_eq!(fs_calls(), calls);
    assert!(fetch_async(page, None, None, &[]).await.is_some());
    assert!(crab_cloudflare::controller::warmup(search).await.ok);
}

#[tokio::test]
async fn crashed_tab_on_login_post_is_recycled_and_retried() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::PostTabCrashed, CfMode::Error);

    let r = crab_cloudflare::clearance::post_form_async("https://login.test/", "login=a&pass=b")
        .await
        .expect("login page");
    assert_eq!(r.body, "<html>logged in</html>");
    assert_eq!(r.cookies, vec![("PHPSESSID".to_string(), "s1".to_string())]);
    assert_eq!(
        fs_calls(),
        vec![
            "sessions.create:crabindex-login_test",
            "request.post:crabindex-login_test",
            "sessions.destroy:crabindex-login_test",
            "sessions.create:crabindex-login_test",
            "request.post:crabindex-login_test",
        ]
    );
}

#[tokio::test]
async fn crawl_lane_uses_crawl_url() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    // main URL unreachable; the crawl lane must use crawlUrl.
    configure("http://127.0.0.1:9/v1", &cf, false, &fs);
    set_modes(FsMode::Ok, CfMode::Error);
    let got =
        crab_core::net::cf::with_crawl_lane(fetch_async("https://lane.test/a", None, None, &[]))
            .await;
    assert_eq!(got.as_deref(), Some("<html>browser page</html>"));
    assert!(fetch_async("https://lane.test/a", None, None, &[])
        .await
        .is_none());
}

#[tokio::test]
async fn disabled_flaresolverr_returns_none() {
    let _s = SERIAL.lock().await;
    let mut c = AppOptions::default();
    c.flaresolverr.enable = false;
    set_current(c);
    assert!(fetch_async("https://off.test/a", None, None, &[])
        .await
        .is_none());
}

#[tokio::test]
async fn warmup_reports_result_json() {
    let _s = SERIAL.lock().await;
    let (fs, cf) = start().await;
    configure(&fs, &cf, false, "");
    set_modes(FsMode::Ok, CfMode::Error);
    let r = crab_cloudflare::controller::warmup("https://warm.test/x").await;
    assert!(r.ok);
    assert_eq!(r.host.as_deref(), Some("warm.test"));
    assert_eq!(r.length, "<html>browser page</html>".len());
    let v = serde_json::to_value(&r).expect("json");
    assert!(v.get("tookSeconds").is_some());

    let bad = crab_cloudflare::controller::warmup("not a url").await;
    assert!(!bad.ok);
    assert_eq!(
        serde_json::to_value(&bad).expect("json"),
        json!({"ok": false, "length": 0, "tookSeconds": 0.0})
    );
}
