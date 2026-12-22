// SPDX-License-Identifier: AGPL-3.0-or-later

//! Browser login commands. Never copy a form, a cookie, or a solver's raw
//! diagnostic into CrabIndex logs, the health card, or the statistics ring.

use crab_core::log::{self, cat};
use crab_core::net::cf::{self, BrowserError, BrowserPost, LoginPage};
use serde_json::{json, Value};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    browser_error, browser_paused, browser_task, call, destroy_session, host_of, record_browser,
    timeout_needs_recycle, touch_session, view, BrowserSession, BrowserTurn, View,
};
use crate::json_util::{val_i32, val_str};
use crate::stats;

fn same_origin(left: &str, right: &str) -> bool {
    let (Ok(left), Ok(right)) = (url::Url::parse(left), url::Url::parse(right)) else {
        return false;
    };
    matches!(left.scheme(), "http" | "https") && left.origin() == right.origin()
}

fn parse_response(root: &Value, url: &str, check_page: bool) -> Result<BrowserPost, BrowserError> {
    if !root["status"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("ok"))
    {
        return Err(browser_error(root["message"].as_str().unwrap_or_default()));
    }

    let solution = &root["solution"];
    let status = val_i32(solution.get("status"))
        .filter(|s| (100..=599).contains(s))
        .ok_or(BrowserError::InvalidPage)? as u16;
    let retry = super::solution_header(solution, "retry-after");
    if status == 429 || retry.is_some() {
        return Err(BrowserError::Limited {
            status,
            until: retry
                .and_then(|value| crab_core::net::http::retry_deadline(value, chrono::Utc::now())),
        });
    }
    if status != 200 {
        return Err(BrowserError::Http(status));
    }
    let final_url = solution["url"].as_str();
    if (check_page && final_url.is_none()) || final_url.is_some_and(|u| !same_origin(url, u)) {
        return Err(BrowserError::InvalidPage);
    }
    let body = val_str(solution.get("response"))
        .filter(|body| !body.trim().is_empty())
        .ok_or(BrowserError::InvalidPage)?;
    if cf::is_challenge_body(&body) {
        return Err(BrowserError::Challenge);
    }
    let cookies = solution["cookies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = val_str(c.get("name")).filter(|n| !n.trim().is_empty())?;
            Some((name, val_str(c.get("value")).unwrap_or_default()))
        })
        .collect();
    Ok(BrowserPost {
        status,
        body,
        cookies,
    })
}

enum Command<'a> {
    Check(&'a LoginPage),
    Post { action: &'a str, form: &'a str },
}

async fn send(
    v: &View,
    session: &BrowserSession,
    command: Command<'_>,
) -> Result<BrowserPost, BrowserError> {
    let (method, url) = match command {
        Command::Check(page) => ("request.get", page.url.as_str()),
        Command::Post { action, .. } => ("request.post", action),
    };
    let mut payload = json!({
        "cmd": method,
        "session": session.name,
        "url": url,
        "maxTimeout": v.max_timeout_ms,
    });
    if let Command::Post { form, .. } = command {
        payload["postData"] = json!(form);
    }

    let started = Instant::now();
    let result = call(&v.url, payload, v.max_timeout_ms as i64 + 30_000)
        .await
        .map_err(|reason| {
            session.set_alive(false);
            browser_error(reason)
        })
        .and_then(|root| parse_response(&root, url, matches!(command, Command::Check(_))))
        .and_then(|response| {
            if let Command::Check(page) = command {
                if !(page.accepts)(&response.body) {
                    return Err(BrowserError::InvalidPage);
                }
            }
            Ok(response)
        });

    let ms = started.elapsed().as_millis() as u64;
    let host = &session.host;
    match &result {
        Ok(_) => {
            // Count both HTTP calls, but only the completed login can end a
            // pause or interrupt a streak of timeouts on the form submission.
            if matches!(command, Command::Check(_)) {
                stats::browser(host, ms, None);
            } else {
                record_browser(host, ms, None);
            }
            touch_session(v, session);
        }
        Err(error) => {
            record_browser(host, ms, Some(&error.to_string()));
            log::error(cat::HOST, format!("{host}: FlareSolverr {method}: {error}"));
            if matches!(
                error,
                BrowserError::TabCrashed | BrowserError::SessionBroken
            ) {
                session.set_alive(false);
            }
        }
    }
    result
}

/// Existing form callers that do not supply a login page.
pub async fn post_form_async(url: &str, form: &str) -> Option<BrowserPost> {
    submit(None, url, form).await.ok()
}

pub(super) async fn submit(
    page: Option<LoginPage>,
    action: &str,
    form: &str,
) -> Result<BrowserPost, BrowserError> {
    let v = view().ok_or(BrowserError::Disabled)?;
    if page.as_ref().is_some_and(|p| !same_origin(&p.url, action)) {
        return Err(BrowserError::InvalidPage);
    }
    let action = action.to_owned();
    let form = form.to_owned();
    browser_task(
        |caller| async move { Some(run(&v, page.as_ref(), &action, &form, &caller).await) },
    )
    .await
    .unwrap_or(Err(BrowserError::Failed))
}

async fn run(
    v: &View,
    page: Option<&LoginPage>,
    action: &str,
    form: &str,
    caller: &CancellationToken,
) -> Result<BrowserPost, BrowserError> {
    let host = host_of(action).ok_or(BrowserError::InvalidPage)?;
    let mut recycled = false;
    loop {
        let mut turn = BrowserTurn::start(v, &host, action, caller)
            .await
            .ok_or_else(|| {
                if browser_paused(&host) || cf::site_paused(action) {
                    BrowserError::Paused
                } else {
                    BrowserError::Unreachable
                }
            })?;
        let result = async {
            if let Some(page) = page {
                send(v, &turn.session, Command::Check(page)).await?;
                // A pending login must not outlive the parser or its site pause.
                if !turn.can_continue(action, caller) {
                    return Err(BrowserError::Paused);
                }
            }
            send(v, &turn.session, Command::Post { action, form }).await
        }
        .await;
        match result {
            Err(BrowserError::Timeout | BrowserError::ChallengeTimeout) => {
                // Release a stalled tab, even if this timeout started host backoff.
                // Never replay the form. Only the next admitted job may start a tab.
                if timeout_needs_recycle(v, &turn.session) {
                    if caller.is_cancelled() || cf::is_paused() {
                        turn.session.set_alive(false);
                    } else {
                        destroy_session(v, &turn.session).await;
                    }
                }
                return result;
            }
            Err(BrowserError::TabCrashed | BrowserError::SessionBroken) if !recycled => {}
            Err(BrowserError::Paused) => return result,
            _ => {
                // A successful preflight alone does not interrupt POST timeouts.
                turn.session.st.lock().consecutive_browser_timeouts = 0;
                return result;
            }
        }
        if caller.is_cancelled()
            || browser_paused(&host)
            || !destroy_session(v, &turn.session).await
        {
            return result;
        }
        recycled = true;
    }
}
