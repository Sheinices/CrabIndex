// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Keep login state local to the configured site and account. A refusal by
//! the site is different from a login form rejected by the tracker.

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::TrackerSettings;
use crab_core::net::{self, cf};
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, login_status};
use crab_core::{conf, rx};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::header::SET_COOKIE;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::{get_browse_html, parser, source, BrowseSession, TRACKER_NAME};

pub(super) static LOGIN_SEMAPHORE: Semaphore = Semaphore::const_new(1);
static COOKIE: Mutex<Option<Session>> = Mutex::new(None);
static LAST_FAILURE: Mutex<Option<Failure>> = Mutex::new(None);

struct Session {
    host: String,
    account: u64,
    cookie: Arc<str>,
}

// A process-local cache key lets a password change invalidate the session
// without keeping another copy of the password or reacting to unrelated edits.
fn account_key(settings: &TrackerSettings) -> u64 {
    static KEYS: Lazy<RandomState> = Lazy::new(RandomState::new);
    KEYS.hash_one((settings.login_u(), settings.login_p()))
}

/// An old response cannot confirm or renew a different account after hot reload.
pub(super) fn check_settings(settings: &TrackerSettings) -> Result<(), &'static str> {
    let c = conf();
    let active = &c.Kinozal;
    if settings.host != active.host
        || settings.cookie_opt() != active.cookie_opt()
        || settings.login_u() != active.login_u()
        || settings.login_p() != active.login_p()
    {
        return Err("Kinozal login settings changed during request");
    }
    Ok(())
}

#[derive(Clone)]
struct Failure {
    host: String,
    until: DateTime<Utc>,
    reason: String,
}

fn recent_failure(host: &str) -> Option<Failure> {
    LAST_FAILURE
        .lock()
        .as_ref()
        .filter(|f| f.host == host.trim_end_matches('/') && f.until > Utc::now())
        .cloned()
}

/// A configured or cached cookie lets the listing run without a new login.
pub(super) fn retry_at(settings: &TrackerSettings) -> Option<DateTime<Utc>> {
    let failure = recent_failure(&settings.host)?;
    cookie_header(settings).is_none().then_some(failure.until)
}

/// A delayed response must not invalidate a newer session, even when the
/// tracker returned exactly the same cookie bytes after renewal.
pub(super) fn forget_cookie(used: Option<&Arc<str>>) {
    let Some(used) = used else {
        return;
    };
    let mut cached = COOKIE.lock();
    if cached
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(&s.cookie, used))
    {
        *cached = None;
    }
}

pub(super) fn cookie_header(settings: &TrackerSettings) -> Option<Arc<str>> {
    if let Some(cookie) = settings.cookie_opt() {
        return Some(Arc::from(cookie));
    }
    COOKIE
        .lock()
        .as_ref()
        .filter(|s| s.host == settings.host && s.account == account_key(settings))
        .map(|s| s.cookie.clone())
}

/// Match entire cookie names, including the case of several pairs on one line.
pub fn extract_cookie_value(lines: &[String], name: &str) -> Option<String> {
    lines
        .iter()
        .flat_map(|line| line.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(k, _)| k.trim() == name)
        .map(|(_, v)| v.trim())
        .next_back()
        .filter(|v| {
            !v.is_empty()
                && !v.eq_ignore_ascii_case("deleted")
                && v.bytes().all(|b| b.is_ascii_graphic())
        })
        .map(str::to_owned)
}

pub fn cookie_from_set_cookies(lines: &[String]) -> Option<String> {
    let uid = extract_cookie_value(lines, "uid")?;
    let pass = extract_cookie_value(lines, "pass")?;
    Some(format!("uid={uid}; pass={pass};"))
}

fn record_failure(host: &str, reason: String) -> String {
    let config = conf();
    if config.Kinozal.host.trim_end_matches('/') != host {
        return reason;
    }
    *LAST_FAILURE.lock() = Some(Failure {
        host: host.to_owned(),
        until: Utc::now() + TimeDelta::minutes(5),
        reason: reason.clone(),
    });
    parser_log::write(TRACKER_NAME, format!("TakeLogin failed: {reason}"));
    login_status::report_for(TRACKER_NAME, &config, Err(reason.clone()));
    reason
}

pub(super) fn login_form(html: &str) -> bool {
    parser::is_login_wall(Some(html))
        && rx::re_i(r"(?s)<form\b[^>]*>.*?</form\s*>")
            .find_iter(html)
            .flatten()
            .any(|form| {
                let form = form.as_str();
                rx::is_match_i(form, r#"<input\b[^>]*\sname\s*=\s*["']?username["'\s/>]"#)
                    && rx::is_match_i(form, r#"<input\b[^>]*\sname\s*=\s*["']?password["'\s/>]"#)
            })
}

fn refusal(body: &str) -> &'static str {
    if body.contains("Не найдено имя пользователя") {
        "unknown username (use the Kinozal nickname)"
    } else if body.contains("Неверный пароль") {
        "wrong password"
    } else if parser::is_logged_in(body) {
        "logged-in page without uid/pass"
    } else {
        "no valid uid/pass cookies in the response"
    }
}

type Form<'a> = [(&'a str, &'a str); 3];

/// Only a confirmed interstitial may use the existing browser login flow.
/// Never replay a form on an ordinary 403, a throttle, or an ambiguous I/O failure.
enum Direct {
    LoggedIn(String),
    Challenge,
}

async fn direct(settings: &TrackerSettings, url: &str, form: &Form<'_>) -> Result<Direct, String> {
    let host = settings.host.trim_end_matches('/');
    let client = net::raw_client(url, settings.useproxy, false)
        .ok_or_else(|| record_failure(host, "HTTP client unavailable".into()))?;
    let response = client
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("user-agent", net::http::USER_AGENT)
        .header("cache-control", "no-cache")
        .header("origin", host)
        .header("referer", format!("{host}/"))
        .form(form)
        .send()
        .await
        .map_err(|error| {
            let reason = if error.is_timeout() {
                "login request timed out"
            } else {
                "login request failed"
            };
            record_failure(host, reason.into())
        })?;

    let status = response.status();
    let code = status.as_u16();
    let headers = response.headers();
    if let Some(reason) = source::note_limit(url, code, headers) {
        return Err(record_failure(host, reason));
    }
    if cf::is_challenge(code, headers) {
        return Ok(Direct::Challenge);
    }
    let cookie = if status.is_success() || status.is_redirection() {
        let lines = headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect::<Vec<_>>();
        cookie_from_set_cookies(&lines)
    } else {
        None
    };
    if status.is_redirection() {
        if let Some(cookie) = cookie {
            return Ok(Direct::LoggedIn(cookie));
        }
    }

    let body = if matches!(code, 200 | 403 | 503) {
        let bytes = net::http::read_body(response, 200_000)
            .await
            .unwrap_or_default();
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => net::cp1251().decode(error.as_bytes()).0.into_owned(),
        }
    } else {
        String::new()
    };
    if cf::is_challenge_body(&body) {
        return Ok(Direct::Challenge);
    }
    if let Some(cookie) = cookie {
        return Ok(Direct::LoggedIn(cookie));
    }
    let reason = if status.is_success() {
        format!("HTTP {code}, {}", refusal(&body))
    } else {
        format!("login refused HTTP {code}")
    };
    Err(record_failure(host, reason))
}

async fn browser(host: &str, url: &str, form: &Form<'_>) -> Result<String, String> {
    let page = cf::LoginPage {
        url: format!("{host}/login.php"),
        accepts: login_form,
    };
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter())
        .finish();
    let response = cf::login(page, url, &body).await.map_err(|error| {
        let reason = match error {
            cf::BrowserError::Limited { status, until } => source::pause(url, status, until),
            cf::BrowserError::Challenge | cf::BrowserError::ChallengeTimeout => {
                format!("{} ({error})", login_status::SITE_VERIFICATION)
            }
            _ => format!("browser login: {error}"),
        };
        record_failure(host, reason)
    })?;
    if login_form(&response.body)
        || response.body.contains("Неверный пароль")
        || response.body.contains("Не найдено имя пользователя")
    {
        return Err(record_failure(host, refusal(&response.body).into()));
    }
    let lines: Vec<_> = response
        .cookies
        .iter()
        .filter(|(k, v)| matches!(k.as_str(), "uid" | "pass") && !v.contains(';'))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    cookie_from_set_cookies(&lines)
        .ok_or_else(|| record_failure(host, format!("browser login: {}", refusal(&response.body))))
}

pub(super) async fn ensure_logged_in() -> Result<(), String> {
    let current = conf();
    source::ensure_ready(&current.Kinozal.host)?;
    if cookie_header(&current.Kinozal).is_some() {
        return Ok(());
    }
    let _permit = tokio::time::timeout(Duration::from_secs(15), LOGIN_SEMAPHORE.acquire())
        .await
        .map_err(|_| "login already in progress")?
        .expect("login semaphore is never closed");
    let c = conf();
    let settings = &c.Kinozal;
    let host = settings.host.trim_end_matches('/');
    source::ensure_ready(host)?;
    if cookie_header(settings).is_some() {
        return Ok(());
    }
    if let Some(failure) = recent_failure(host) {
        return Err(format!(
            "{} (retry after {})",
            failure.reason, failure.until
        ));
    }
    if settings.login_u().trim().is_empty() || settings.login_p().trim().is_empty() {
        return Err("credentials not configured (set Kinozal.login.u/p or Kinozal.cookie)".into());
    }
    let site = url::Url::parse(host).map_err(|_| "invalid Kinozal.host")?;
    let domain = site.host_str().ok_or("invalid Kinozal.host")?;
    let form = [
        ("username", settings.login_u()),
        ("password", settings.login_p()),
        ("returnto", ""),
    ];
    let action = format!("{host}/takelogin.php");
    let guarded = cf::is_guarded(domain);
    let result = if guarded {
        Direct::Challenge
    } else {
        direct(settings, &action, &form).await?
    };
    let (cookie, message) = match result {
        Direct::LoggedIn(cookie) => {
            cf::unguard(domain);
            (cookie, "TakeLogin OK")
        }
        Direct::Challenge => {
            if !guarded {
                cf::mark_guarded(domain);
            }
            let cookie = browser(host, &action, &form).await?;
            (cookie, "TakeLogin OK (browser)")
        }
    };
    check_settings(settings)?;
    *COOKIE.lock() = Some(Session {
        host: settings.host.clone(),
        account: account_key(settings),
        cookie: cookie.into(),
    });
    *LAST_FAILURE.lock() = None;
    login_status::report_for(TRACKER_NAME, &c, Ok(()));
    parser_log::write(TRACKER_NAME, message);
    Ok(())
}

pub(super) async fn login_for_job(ct: &CancellationToken) -> anyhow::Result<()> {
    ct.run_until_cancelled(ensure_logged_in())
        .await
        .ok_or(trackers::Cancelled)?
        .map_err(|reason| anyhow::anyhow!("login failed: {reason}"))
}

/// Check the current session first. A blocked or unavailable listing says
/// nothing about the validity of the session or the account password.
pub fn login_checker() -> login_status::Checker {
    Arc::new(|| {
        Box::pin(async {
            let c = conf();
            let host = c.Kinozal.host.trim_end_matches('/');
            let session = BrowseSession::new(&c.Kinozal);
            let Some(cookie) = session.cookie.as_ref() else {
                return ensure_logged_in().await;
            };
            let url = format!("{host}/browse.php?c=45&page=0");
            let html = get_browse_html(&session, &url, &trackers::app_stopping())
                .await
                .map_err(|e| e.to_string())?;
            if html.as_deref().is_some_and(parser::is_logged_in) {
                return Ok(());
            }
            if c.Kinozal.cookie_opt().is_some() || !html.as_deref().is_some_and(login_form) {
                return Err("could not verify Kinozal session".into());
            }
            forget_cookie(Some(cookie));
            ensure_logged_in().await
        })
    })
}
