// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Browser (FlareSolverr) fetches for hosts behind Cloudflare.
//!
//! Hosts behind Cloudflare: FlareSolverr solves the challenge and yields `cf_clearance`.
//! Pages are then fetched by [`crate::cffetch`] (localhost cffetch, Chrome TLS). Each host
//! gets its own Chromium session, otherwise kinozal and anibelka would share a tab.
//!
//! Challenge detection and guarded-host bookkeeping live in `crab_core::net::cf`.

use chrono::{DateTime, Duration, Utc};
use dashmap::DashMap;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crab_core::conf;
use crab_core::config::FlareSolverrSettings;
use crab_core::log::{self, cat};
use crab_core::net::cf::{self, BrowserError};

use crate::cffetch::{self, Clearance};
use crate::json_util::{error_type_name, val_i32, val_str};
use crate::stats::{self, ErrorKind};

const SESSION_PREFIX: &str = "crabindex";

/// Config snapshot with the lane-specific solver URL.
#[derive(Clone, Debug)]
struct View {
    url: String,
    warmup: bool,
    max_timeout_ms: i32,
    browser_timeout_retries: i32,
    recycle_after_timeouts: i32,
    max_sessions: usize,
}

impl View {
    fn with_url(c: &FlareSolverrSettings, url: &str) -> Self {
        View {
            url: url.to_string(),
            warmup: false,
            max_timeout_ms: c.maxTimeoutMs,
            browser_timeout_retries: c.browserTimeoutRetries.max(0),
            recycle_after_timeouts: c.recycleAfterTimeouts.max(1),
            max_sessions: c.maxSessions.max(1) as usize,
        }
    }
}

/// FlareSolverr settings view: `None` when FlareSolverr is disabled. In the crawl lane the
/// non-empty `crawlUrl` is used instead of `url`.
fn view() -> Option<View> {
    let c = conf();
    let fs = &c.flaresolverr;
    if !fs.enable || fs.url.trim().is_empty() {
        return None;
    }
    let url = if cf::is_crawl_lane() && !fs.crawlUrl.trim().is_empty() {
        &fs.crawlUrl
    } else {
        &fs.url
    };
    Some(View::with_url(fs, url))
}

struct SessionState {
    alive: bool,
    may_exist: bool,
    last_use: DateTime<Utc>,
    consecutive_browser_timeouts: i32,
}

struct BrowserSession {
    name: String,
    host: String,
    solver_url: String,
    /// One request per session at a time.
    gate: Arc<tokio::sync::Mutex<()>>,
    st: Mutex<SessionState>,
}

impl BrowserSession {
    fn alive(&self) -> bool {
        self.st.lock().alive
    }
    fn set_alive(&self, v: bool) {
        self.st.lock().alive = v;
    }
}

static SESSIONS: Lazy<DashMap<String, Arc<BrowserSession>>> = Lazy::new(DashMap::new);
static SOLVER_GATES: Lazy<DashMap<String, Arc<tokio::sync::Mutex<()>>>> = Lazy::new(DashMap::new);
static PENDING_DESTROYS: Lazy<DashMap<String, (String, String)>> = Lazy::new(DashMap::new);
static RENEW_GATES: Lazy<DashMap<String, Arc<Semaphore>>> = Lazy::new(DashMap::new);
static IDLE_TIMER: AtomicBool = AtomicBool::new(false);

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

const RENEW_WAIT_SECS: i64 = 100;

fn solver_gate(url: &str) -> Arc<tokio::sync::Mutex<()>> {
    SOLVER_GATES
        .entry(url.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Dropping an HTTP handler or a parser future cancels queued work and retries.
/// A command already sent to FlareSolverr must finish under the solver lock:
/// closing its HTTP connection would leave Chromium running without that lock.
async fn browser_task<T, F>(work: impl FnOnce(CancellationToken) -> F) -> Option<T>
where
    T: Send + 'static,
    F: Future<Output = Option<T>> + Send + 'static,
{
    let caller = CancellationToken::new();
    let _cancel_on_drop = caller.clone().drop_guard();
    tokio::spawn(work(caller)).await.ok().flatten()
}

fn browser_paused(host: &str) -> bool {
    cf::is_paused() || crate::backoff::retry_at(host).is_some()
}

async fn solver_turn(
    v: &View,
    host: &str,
    caller: &CancellationToken,
) -> Option<OwnedMutexGuard<()>> {
    if browser_paused(host) {
        return None;
    }
    let lock = solver_gate(&v.url).lock_owned();
    let guard = caller.run_until_cancelled(lock).await?;
    // The request ahead of us may have just put this host on pause.
    if caller.is_cancelled() || browser_paused(host) {
        return None;
    }
    Some(guard)
}

/// One page attempt, including any required session setup. A retry must
/// acquire both locks again because another host may have used the last tab.
struct BrowserTurn {
    session: Arc<BrowserSession>,
    probe: Option<crate::backoff::Probe>,
    _session_lock: OwnedMutexGuard<()>,
    _solver_lock: OwnedMutexGuard<()>,
}

impl BrowserTurn {
    async fn start(v: &View, host: &str, url: &str, caller: &CancellationToken) -> Option<Self> {
        let solver = solver_turn(v, host, caller).await?;
        if cf::site_paused(url) {
            return None;
        }
        // A request that was ahead of a queued keep-alive may have timed out.
        // A keep-alive never owns the probe, even if the deadline just passed.
        let probe = if v.warmup {
            if !crate::backoff::allow_warmup(host) {
                return None;
            }
            None
        } else {
            crate::backoff::admit(host).ok()?
        };
        let session = session_for_host(v, host);
        let gate = session.gate.clone().lock_owned().await;
        let ready = session.alive() || create_session(v, &session, caller).await;
        let mut turn = Self {
            session,
            probe,
            _session_lock: gate,
            _solver_lock: solver,
        };
        (turn.can_continue(url, caller) && ready).then_some(turn)
    }

    // Another lane may have paused the host during setup or form validation.
    // A turn holding the probe must still be able to finish the login.
    fn can_continue(&mut self, url: &str, caller: &CancellationToken) -> bool {
        let paused = self.probe.is_none() && crate::backoff::retry_at(&self.session.host).is_some();
        if caller.is_cancelled() || cf::is_paused() || cf::site_paused(url) || paused {
            if let Some(probe) = self.probe.take() {
                probe.cancel();
            }
            return false;
        }
        true
    }
}

/// FlareSolverr session id for a host, charset `[A-Za-z0-9_-]`.
/// `kinozal.guru` → `crabindex-kinozal_guru`.
pub fn session_name_for(host: Option<&str>) -> String {
    let Some(host) = host.filter(|h| !h.trim().is_empty()) else {
        return SESSION_PREFIX.to_string();
    };
    let mut s = String::with_capacity(SESSION_PREFIX.len() + 1 + host.len());
    s.push_str(SESSION_PREFIX);
    s.push('-');
    for c in host.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
            s.push(c);
        } else {
            s.push('_');
        }
    }
    s
}

fn session_for_host(v: &View, host: &str) -> Arc<BrowserSession> {
    let name = session_name_for(Some(host));
    let k = format!("{}\n{}", v.url, name);
    SESSIONS
        .entry(k)
        .or_insert_with(|| {
            Arc::new(BrowserSession {
                name,
                host: host.to_lowercase(),
                solver_url: v.url.clone(),
                gate: Arc::new(tokio::sync::Mutex::new(())),
                st: Mutex::new(SessionState {
                    alive: false,
                    may_exist: false,
                    last_use: DateTime::<Utc>::MIN_UTC,
                    consecutive_browser_timeouts: 0,
                }),
            })
        })
        .value()
        .clone()
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
}

fn is_our_session(name: &str) -> bool {
    name.strip_prefix(SESSION_PREFIX)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
}

// ---------------------------------------------------------------- fetching a page

enum FastOutcome {
    NotAvailable,
    Done(cf::Page),
    PageFailed,
    ClearanceLost,
}

#[derive(PartialEq, Eq, Debug)]
enum FetchOutcome {
    Ok,
    Refused {
        status: u16,
        retry_after: Option<String>,
    },
    PageFailed,
    BrowserTimeout,
    BrowserFailed,
}

/// Page through cffetch fast path, then the browser.
/// Browser timeout: retry the same session first; destroy only after `recycleAfterTimeouts`
/// in a row (or immediately on an explicit session error). `referer` / `extra_headers`
/// go to cffetch only (FlareSolverr v2 drops `headers`).
pub async fn fetch_async(
    url: &str,
    cookie: Option<&str>,
    referer: Option<&str>,
    extra_headers: &[(String, String)],
) -> Option<String> {
    fetch_with(view()?, url, cookie, referer, extra_headers)
        .await?
        .into_body()
}

pub(crate) async fn warmup(url: &str) -> Option<String> {
    let mut v = view()?;
    v.warmup = true;
    fetch_with(v, url, None, None, &[]).await?.into_body()
}

async fn fetch_with(
    v: View,
    url: &str,
    cookie: Option<&str>,
    referer: Option<&str>,
    extra_headers: &[(String, String)],
) -> Option<cf::Page> {
    if url.trim().is_empty() {
        return None;
    }
    let host = host_of(url)?;

    let mut renewal = None;
    for _round in 0..3 {
        if cf::site_paused(url) {
            return None;
        }
        match try_fast(&host, url, cookie, referer, extra_headers).await {
            FastOutcome::Done(page) => return Some(page),
            FastOutcome::PageFailed => return None,
            FastOutcome::NotAvailable => break,
            FastOutcome::ClearanceLost => {}
        }
        if browser_paused(&host) {
            return None;
        }
        renewal = acquire_renewal(&host).await;
        if renewal.is_some() {
            break;
        }
    }

    let url = url.to_string();
    let cookie = cookie.map(str::to_string);
    browser_task(|caller| async move {
        let _renewal = renewal;
        fetch_browser(&v, &host, &url, cookie.as_deref(), &caller).await
    })
    .await
}

async fn fetch_browser(
    v: &View,
    host: &str,
    url: &str,
    cookie: Option<&str>,
    caller: &CancellationToken,
) -> Option<cf::Page> {
    let mut retries = Retries::default();
    let mut recycled = false;
    loop {
        // A retry goes to the back of the queue. Even the delay must be
        // outside both locks, so a different site can use the solver.
        if retries.pending() {
            caller
                .run_until_cancelled(tokio::time::sleep(std::time::Duration::from_millis(1500)))
                .await?;
        }
        let turn = BrowserTurn::start(v, host, url, caller).await?;
        let session = turn.session.as_ref();
        let (outcome, html, fail) = request(v, session, url, cookie, caller).await;
        // Count each command on the tab that ran it, including a retry and
        // the timeout that put the host on pause.
        let at_limit = if outcome == FetchOutcome::BrowserTimeout {
            timeout_needs_recycle(v, session)
        } else {
            session.st.lock().consecutive_browser_timeouts = 0;
            false
        };
        if outcome == FetchOutcome::Ok {
            touch_session(v, session);
            return html.map(cf::Page::Html);
        }
        if let FetchOutcome::Refused {
            status,
            retry_after,
        } = outcome
        {
            return Some(cf::Page::Refused {
                status,
                retry_after,
            });
        }

        let message = fail.as_deref().unwrap_or_default();
        let cleanup = recycled || message == CHALLENGE_HTML_MSG;
        if caller.is_cancelled() || cf::is_paused() {
            // Let the idle cleaner handle a broken tab. The former caller
            // must not start another solver command.
            if cleanup || at_limit || is_session_broken_message(message) {
                session.set_alive(false);
            }
            return None;
        }

        let paused = cf::site_paused(url)
            || crate::backoff::retry_at(host).is_some()
            || (v.warmup && !crate::backoff::allow_warmup(host));
        if !paused && !at_limit && retries.schedule(v, &outcome, message) {
            continue;
        }
        if cleanup || (paused && at_limit) {
            destroy_session(v, session).await;
            return None;
        }
        if paused || (!at_limit && outcome != FetchOutcome::BrowserFailed) {
            if is_session_broken_message(message) {
                session.set_alive(false);
            }
            return None;
        }
        if outcome == FetchOutcome::BrowserFailed {
            log::warn(
                cat::HOST,
                format!("{}: FlareSolverr session recycle - {message}", session.host),
            );
        }
        if !destroy_session(v, session).await {
            return None;
        }
        recycled = true;
        retries = Retries::default();
    }
}

fn timeout_needs_recycle(v: &View, session: &BrowserSession) -> bool {
    let n = {
        let mut st = session.st.lock();
        st.consecutive_browser_timeouts += 1;
        st.consecutive_browser_timeouts
    };
    let limit = v.recycle_after_timeouts;
    log::warn(
        cat::HOST,
        format!(
            "{}: FlareSolverr browser timeout ({n}/{limit})",
            session.host
        ),
    );
    n >= limit
}

/// Hold the per-host permit until this renewal finishes, including early exits.
async fn acquire_renewal(host: &str) -> Option<OwnedSemaphorePermit> {
    let gate = RENEW_GATES
        .entry(host.to_lowercase())
        .or_insert_with(|| Arc::new(Semaphore::new(1)))
        .clone();
    if let Ok(permit) = gate.clone().try_acquire_owned() {
        return Some(permit);
    }
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(RENEW_WAIT_SECS as u64);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if browser_paused(host) || cffetch::for_host(host).is_some() || gate.available_permits() > 0
        {
            break;
        }
    }
    None
}

async fn try_fast(
    host: &str,
    url: &str,
    cookie: Option<&str>,
    referer: Option<&str>,
    extra_headers: &[(String, String)],
) -> FastOutcome {
    // cffetch without cookie first (TLS impersonation): some hosts reject the plain client
    // without serving a challenge - no need to pay the full browser timeout for them.
    let Some(clearance) = cffetch::for_host(host).or_else(|| cffetch::for_uncleared(host)) else {
        return FastOutcome::NotAvailable;
    };

    let merged = merge_cookies(clearance.cookies.as_deref(), cookie);
    let request_headers = extra_browser_headers(referer, extra_headers);
    let c = Clearance {
        cookies: merged,
        user_agent: clearance.user_agent.clone(),
        at: clearance.at,
    };

    let cffetch::Response {
        status,
        body,
        mitigated,
        retry_after,
    } = cffetch::get_page(
        url,
        &c,
        if request_headers.is_empty() {
            None
        } else {
            Some(&request_headers)
        },
    )
    .await;

    if status == 0 {
        return FastOutcome::NotAvailable;
    }
    // A site-directed limit takes precedence over all browser fallbacks.
    if status == 429 || ((400..=599).contains(&status) && retry_after.is_some()) {
        stats::fast(host, false);
        return FastOutcome::Done(cf::Page::Refused {
            status: status as u16,
            retry_after,
        });
    }
    if cffetch::clearance_lost(status, body.as_deref(), mitigated) {
        stats::fast(host, false);
        if cffetch::should_drop_clearance(host) {
            cffetch::forget(host);
            stats::clearance_renewal(host);
            return FastOutcome::ClearanceLost;
        }
        return FastOutcome::NotAvailable;
    }
    if status == 200 {
        if let Some(b) = body.as_ref().filter(|b| !b.trim().is_empty()) {
            stats::fast(host, true);
            crate::backoff::site_available(host);
            return FastOutcome::Done(cf::Page::Html(b.clone()));
        }
    }
    stats::fast(host, false);
    // Old cffetch ignores JSON `headers`; Ultradox nginx 503s without Referer.
    // Not PageFailed - fall through to FlareSolverr.
    if should_skip_fast_path_for_origin_503(status, body.as_deref(), referer) {
        return FastOutcome::NotAvailable;
    }
    if (400..=599).contains(&status) {
        if matches!(status, 404 | 410) {
            crate::backoff::site_available(host);
        }
        return FastOutcome::Done(cf::Page::Refused {
            status: status as u16,
            retry_after: None,
        });
    }
    FastOutcome::PageFailed
}

/// Origin nginx 503 with a Referer set: let the browser try instead of failing the page.
pub fn should_skip_fast_path_for_origin_503(
    status: i32,
    body: Option<&str>,
    referer: Option<&str>,
) -> bool {
    if status != 503 || referer.map(|r| r.trim().is_empty()).unwrap_or(true) {
        return false;
    }
    match body {
        None | Some("") => true,
        Some(b) => b
            .to_lowercase()
            .contains(&"503 Service Temporarily Unavailable".to_lowercase()),
    }
}

/// Merge browser cookies with the caller's (caller wins per name).
fn merge_cookies(from_browser: Option<&str>, from_caller: Option<&str>) -> Option<String> {
    if from_caller.map(|c| c.trim().is_empty()).unwrap_or(true) {
        return from_browser.map(str::to_string);
    }
    let mut jar: IndexMap<String, (String, String)> = IndexMap::new();
    for source in [from_browser, from_caller] {
        let Some(source) = source.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        for part in source.split(';') {
            let Some(eq) = part.find('=').filter(|&e| e > 0) else {
                continue;
            };
            let name = part[..eq].trim();
            if name.is_empty() {
                continue;
            }
            let val = part[eq + 1..].trim().to_string();
            match jar.get_mut(&name.to_lowercase()) {
                Some(slot) => slot.1 = val,
                None => {
                    jar.insert(name.to_lowercase(), (name.to_string(), val));
                }
            }
        }
    }
    Some(
        jar.values()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn ci_set(map: &mut IndexMap<String, String>, key: &str, val: String) {
    if let Some(k) = map.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned() {
        map.insert(k, val);
    } else {
        map.insert(key.to_string(), val);
    }
}

/// Header lookup ignoring case.
pub fn header_ci<'a>(map: &'a IndexMap<String, String>, key: &str) -> Option<&'a String> {
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// Forward the Referer, content negotiation and the fixed AJAX marker used by Kinozal.
/// Cookie and User-Agent stay on their own fields so the TLS path is not overwritten.
pub fn extra_browser_headers(
    referer: Option<&str>,
    extra_headers: &[(String, String)],
) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    if let Some(r) = referer.filter(|r| !r.trim().is_empty()) {
        ci_set(&mut headers, "Referer", r.trim().to_string());
    }
    for (name, val) in extra_headers {
        if name.trim().is_empty() {
            continue;
        }
        let key = name.trim();
        if key.eq_ignore_ascii_case("X-Requested-With") && val == "XMLHttpRequest" {
            ci_set(&mut headers, "X-Requested-With", val.clone());
            continue;
        }
        let forwarded = ["Referer", "Accept", "Accept-Language"]
            .iter()
            .any(|h| key.eq_ignore_ascii_case(h));
        if !forwarded {
            continue;
        }
        ci_set(&mut headers, key, val.clone());
    }
    headers
}

async fn remember_clearance(url: &str, solution: &Value) {
    if !cffetch::enabled() {
        return;
    }
    let Some(host) = host_of(url) else { return };
    if cffetch::for_host(&host).is_some() {
        return;
    }
    let Some(jar) = solution
        .get("cookies")
        .and_then(|j| j.as_array())
        .filter(|j| !j.is_empty())
    else {
        return;
    };

    let mut parts = Vec::new();
    for c in jar {
        let Some(name) = val_str(c.get("name")).filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        parts.push(format!(
            "{name}={}",
            val_str(c.get("value")).unwrap_or_default()
        ));
    }
    let cookies = parts.join("; ");
    if cookies.trim().is_empty() {
        return;
    }
    let candidate = Clearance {
        cookies: Some(cookies),
        user_agent: val_str(solution.get("userAgent")),
        at: Utc::now(),
    };

    if !cffetch::validate_async(url, &candidate).await {
        cffetch::block_fast_path(&host);
        return;
    }
    cffetch::remember(
        &host,
        candidate.cookies.as_deref(),
        candidate.user_agent.as_deref(),
    );
}

/// Destroy and recreate the host's Chromium session
/// (stale-shell storms). No-op when FlareSolverr is disabled.
pub async fn recycle_session(host: &str) {
    let Some(v) = view() else { return };
    if host.trim().is_empty() {
        return;
    }
    let host = host.to_string();
    browser_task(|caller| async move {
        let _solver = solver_turn(&v, &host, &caller).await?;
        let session = session_for_host(&v, &host);
        let _gate = session.gate.lock().await;
        log::warn(
            cat::HOST,
            format!(
                "{host}: FlareSolverr session recycle requested ({})",
                session.name
            ),
        );
        if destroy_session(&v, &session).await {
            session.st.lock().consecutive_browser_timeouts = 0;
            create_session(&v, &session, &caller).await;
        }
        Some(())
    })
    .await;
}

fn touch_session(_v: &View, session: &BrowserSession) {
    session.st.lock().last_use = Utc::now();
    arm_idle_timer();
}

/// Same-session retries before escalating: on a browser timeout (`browserTimeoutRetries`) and
/// when FlareSolverr reports "ok" with the interstitial still in the page ("challenge html in
/// solution"). The latter is FlareSolverr not recognising the current Cloudflare markup and
/// answering before the challenge auto-resolves; the same session usually returns the real page
/// a moment later, so a couple of quick re-requests beat failing the fetch and re-guarding the host.
const CHALLENGE_HTML_RETRIES: u32 = 2;
const CHALLENGE_HTML_MSG: &str = "challenge html in solution";

#[derive(Default)]
struct Retries {
    timeouts: i32,
    challenges: u32,
}

impl Retries {
    fn pending(&self) -> bool {
        self.timeouts > 0 || self.challenges > 0
    }

    fn schedule(&mut self, v: &View, outcome: &FetchOutcome, msg: &str) -> bool {
        match outcome {
            FetchOutcome::PageFailed
                if msg == CHALLENGE_HTML_MSG && self.challenges < CHALLENGE_HTML_RETRIES =>
            {
                self.challenges += 1;
                log::warn(
                    cat::HOST,
                    format!(
                        "FlareSolverr returned the challenge page as solved - same-session retry {}/{CHALLENGE_HTML_RETRIES}",
                        self.challenges
                    ),
                );
            }
            FetchOutcome::BrowserTimeout if self.timeouts < v.browser_timeout_retries => {
                self.timeouts += 1;
                log::warn(
                    cat::HOST,
                    format!(
                        "FlareSolverr browser timeout - same-session retry {}/{}",
                        self.timeouts, v.browser_timeout_retries
                    ),
                );
            }
            _ => return false,
        }
        true
    }
}

async fn request(
    v: &View,
    session: &BrowserSession,
    url: &str,
    cookie: Option<&str>,
    caller: &CancellationToken,
) -> (FetchOutcome, Option<String>, Option<String>) {
    let started = std::time::Instant::now();
    let mut r = request_inner(v, session, url, cookie, caller).await;
    let ms = started.elapsed().as_millis() as u64;
    let error = r.2.as_deref();
    if matches!(
        r.0,
        FetchOutcome::Refused {
            status: 404 | 410,
            retry_after: None
        }
    ) {
        // A missing topic is a page error, but the browser reached the site.
        stats::browser(&session.host, ms, error);
        crate::backoff::note(&session.host, true);
    } else if record_browser(&session.host, ms, error) == Some(ErrorKind::BrowserTimeout) {
        r.0 = FetchOutcome::BrowserTimeout;
    }
    r
}

/// Use the same classification for the dashboard, host pause and session retries.
fn record_browser(host: &str, ms: u64, error: Option<&str>) -> Option<ErrorKind> {
    let kind = stats::browser(host, ms, error);
    let paused = match kind {
        Some(stats::ErrorKind::BrowserTimeout) => crate::backoff::note_timeout(host),
        other => crate::backoff::note(host, other.is_none()),
    };
    if paused {
        log_browser_pause(host);
    }
    kind
}

fn log_browser_pause(host: &str) {
    let Some(pause) = crate::backoff::active()
        .into_iter()
        .find(|b| b.host.eq_ignore_ascii_case(host))
    else {
        return;
    };
    let cause = if pause.timeout_streak > 0 {
        format!("{} тайм-аута подряд", pause.timeout_streak)
    } else {
        format!(
            "успешных {:.0}% из {} за 30 минут",
            pause.ok_ratio * 100.0,
            pause.window_requests
        )
    };
    log::warn(
        cat::HOST,
        format!(
            "{host}: браузерные запросы приостановлены до {} ({cause}, пауза №{})",
            pause.until.format("%H:%M UTC"),
            pause.level + 1
        ),
    );
}

/// A solver diagnostic can include request data, even on a GET in an existing session.
fn browser_error(message: &str) -> BrowserError {
    match stats::classify(message) {
        ErrorKind::TabCrashed => BrowserError::TabCrashed,
        ErrorKind::BrowserTimeout if message.to_ascii_lowercase().contains("challenge") => {
            BrowserError::ChallengeTimeout
        }
        ErrorKind::BrowserTimeout => BrowserError::Timeout,
        ErrorKind::Unreachable => BrowserError::Unreachable,
        _ if is_session_broken_message(message) => BrowserError::SessionBroken,
        ErrorKind::ChallengeFailed => BrowserError::Challenge,
        _ => BrowserError::Failed,
    }
}

fn solution_header<'a>(solution: &'a Value, name: &str) -> Option<&'a str> {
    solution
        .get("headers")?
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.as_str())
}

async fn request_inner(
    v: &View,
    session: &BrowserSession,
    url: &str,
    cookie: Option<&str>,
    caller: &CancellationToken,
) -> (FetchOutcome, Option<String>, Option<String>) {
    let mut payload = Map::new();
    payload.insert("cmd".into(), json!("request.get"));
    payload.insert("session".into(), json!(session.name));
    payload.insert("url".into(), json!(url));
    payload.insert("maxTimeout".into(), json!(v.max_timeout_ms));
    let jar = parse_cookies(cookie);
    if !jar.is_empty() {
        payload.insert("cookies".into(), Value::Array(jar));
    }
    // FlareSolverr v2 removed `headers`; proxy only via PROXY_* of the FlareSolverr container.

    let root = match call(
        &v.url,
        Value::Object(payload),
        v.max_timeout_ms as i64 + 30_000,
    )
    .await
    {
        Ok(root) => root,
        Err(reason) => {
            session.set_alive(false);
            return (FetchOutcome::BrowserFailed, None, Some(reason.into()));
        }
    };

    if !val_str(root.get("status"))
        .map(|s| s.eq_ignore_ascii_case("ok"))
        .unwrap_or(false)
    {
        let message = browser_error(root["message"].as_str().unwrap_or_default()).to_string();
        log::error(
            cat::HOST,
            format!("{}: FlareSolverr отказал: {message}", session.host),
        );
        return (FetchOutcome::BrowserFailed, None, Some(message));
    }

    let solution = &root["solution"];
    let status = val_i32(solution.get("status")).unwrap_or(0);
    let html = val_str(solution.get("response"));

    if (400..=599).contains(&status) {
        let retry_after = solution_header(solution, "retry-after").map(str::to_owned);
        let challenge = solution_header(solution, "cf-mitigated").is_some()
            || html.as_deref().is_some_and(cf::is_challenge_body);
        if status == 429 || retry_after.is_some() || !challenge {
            return (
                FetchOutcome::Refused {
                    status: status as u16,
                    retry_after,
                },
                None,
                Some(format!("http {status}")),
            );
        }
    }

    let Some(html) = html.filter(|h| status == 200 && !h.trim().is_empty()) else {
        return (
            FetchOutcome::PageFailed,
            None,
            Some(format!("http {status}")),
        );
    };

    // FS sometimes reports ok with the interstitial page - not a success.
    if cf::is_challenge_body(&html) {
        return (
            FetchOutcome::PageFailed,
            None,
            Some("challenge html in solution".into()),
        );
    }
    // Origin nginx 503 behind CF: FS still reports solution.status=200.
    if html.encode_utf16().count() < 2000
        && html
            .to_lowercase()
            .contains("503 service temporarily unavailable")
    {
        return (FetchOutcome::PageFailed, None, Some("origin 503".into()));
    }

    caller
        .run_until_cancelled(remember_clearance(url, solution))
        .await;
    (FetchOutcome::Ok, Some(html), None)
}

pub(crate) fn is_browser_timeout_message(message: &str) -> bool {
    stats::classify(message) == stats::ErrorKind::BrowserTimeout
}

/// The browser behind the session is gone: crashed tab, deleted or unknown session. The only
/// recovery is `sessions.destroy` + `sessions.create` - `sessions.create` alone answers
/// "already exists" and hands back the same dead tab.
pub(crate) fn is_session_broken_message(message: &str) -> bool {
    if message.is_empty() {
        return false;
    }
    let l = message.to_lowercase();
    if l.contains("tab crashed")
        || l.contains("page crash")
        || l.contains("invalid session id")
        || l.contains("chrome not reachable")
    {
        return true;
    }
    // "Session not found" / "Session timeout" - not to be confused with request timeout.
    l.contains("session") && !is_browser_timeout_message(message)
}

fn parse_cookies(cookie: Option<&str>) -> Vec<Value> {
    let mut list = Vec::new();
    let Some(cookie) = cookie.filter(|c| !c.trim().is_empty()) else {
        return list;
    };
    for part in cookie.split(';') {
        let Some(eq) = part.find('=').filter(|&e| e > 0) else {
            continue;
        };
        let name = part[..eq].trim();
        let value = part[eq + 1..].trim();
        if !name.is_empty() {
            list.push(json!({ "name": name, "value": value }));
        }
    }
    list
}

// ---------------------------------------------------------------- sessions

async fn create_session(v: &View, session: &BrowserSession, caller: &CancellationToken) -> bool {
    if caller.is_cancelled() || cf::is_paused() {
        return false;
    }
    let ready = make_room(v, session, caller).await;
    if caller.is_cancelled() || cf::is_paused() {
        return false;
    }
    if !ready {
        record_browser(
            &session.host,
            0,
            Some("session inventory or cleanup failed"),
        );
        return false;
    }
    {
        let mut state = session.st.lock();
        state.may_exist = true;
        state.last_use = Utc::now();
    }
    arm_idle_timer();
    let root = call(
        &v.url,
        json!({ "cmd": "sessions.create", "session": session.name }),
        v.max_timeout_ms as i64 + 30_000,
    )
    .await;
    let ok = root
        .as_ref()
        .map(|r| {
            val_str(r.get("status"))
                .map(|s| s.eq_ignore_ascii_case("ok"))
                .unwrap_or(false)
                || val_str(r.get("message"))
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains("already exists")
        })
        .unwrap_or(false);
    session.set_alive(ok);
    if ok {
        session.st.lock().consecutive_browser_timeouts = 0;
        stats::session_created(&session.host);
        log::warn(
            cat::HOST,
            format!("FlareSolverr: сессия {} создана", session.name),
        );
    } else {
        let reason = match root {
            Ok(r) => browser_error(r["message"].as_str().unwrap_or_default()),
            Err(reason) => browser_error(reason),
        };
        record_browser(
            &session.host,
            0,
            Some(&format!("session create failed: {reason}")),
        );
        log::error(
            cat::HOST,
            format!(
                "FlareSolverr: сессию {} создать не удалось: {reason}",
                session.name
            ),
        );
    }
    ok
}

async fn destroy_remote(url: &str, name: &str) -> bool {
    let key = format!("{url}\n{name}");
    PENDING_DESTROYS.insert(key.clone(), (url.to_string(), name.to_string()));
    arm_idle_timer();
    let root = call(
        url,
        json!({ "cmd": "sessions.destroy", "session": name }),
        60_000,
    )
    .await;
    let ok = root.as_ref().is_ok_and(|response| {
        let message = val_str(response.get("message"))
            .unwrap_or_default()
            .to_lowercase();
        let absent = message.contains("session")
            && (message.contains("not found")
                || message.contains("does not exist")
                || message.contains("doesn't exist"));
        val_str(response.get("status")).is_some_and(|status| status.eq_ignore_ascii_case("ok"))
            || absent
    });
    if !ok {
        log::warn(
            cat::HOST,
            format!("FlareSolverr: закрытие {name} не подтверждено, повторим уборку"),
        );
    } else {
        PENDING_DESTROYS.remove(&key);
        if let Some(session) = SESSIONS.get(&key) {
            let mut state = session.st.lock();
            state.alive = false;
            state.may_exist = false;
        }
    }
    ok
}

async fn destroy_session(v: &View, session: &BrowserSession) -> bool {
    session.set_alive(false);
    if !destroy_remote(&v.url, &session.name).await {
        return false;
    }
    session.st.lock().may_exist = false;
    stats::session_recycled(&session.host);
    true
}

async fn make_room(v: &View, session: &BrowserSession, caller: &CancellationToken) -> bool {
    let Some(remote) = list_solver_sessions(&v.url).await else {
        log::warn(
            cat::HOST,
            "FlareSolverr: список сессий недоступен, новый браузер не создаём",
        );
        return false;
    };
    // All commands for this solver share its gate. A confirmed inventory supersedes
    // local state left behind by a timed-out create or a solver restart.
    let known: Vec<_> = SESSIONS
        .iter()
        .filter(|entry| entry.solver_url == v.url)
        .map(|entry| entry.value().clone())
        .collect();
    for other in &known {
        if !remote.contains(&other.name) {
            let mut state = other.st.lock();
            state.alive = false;
            state.may_exist = false;
        }
    }
    PENDING_DESTROYS.retain(|_, (url, name)| url != &v.url || remote.contains(name));
    if remote.contains(&session.name) {
        session.st.lock().may_exist = true;
        if caller.is_cancelled() || cf::is_paused() {
            return false;
        }
        if !destroy_session(v, session).await {
            return false;
        }
    }
    let mut candidates: Vec<_> = remote
        .into_iter()
        .filter(|name| is_our_session(name) && name != &session.name)
        .map(|name| {
            let last_use = known
                .iter()
                .find(|other| other.name == name)
                .map(|other| other.st.lock().last_use)
                .unwrap_or(DateTime::<Utc>::MIN_UTC);
            (name, last_use)
        })
        .collect();
    candidates.sort_by_key(|candidate| candidate.1);
    let remove_count = candidates
        .len()
        .saturating_add(1)
        .saturating_sub(v.max_sessions);
    for (name, _) in candidates.into_iter().take(remove_count) {
        if caller.is_cancelled() || cf::is_paused() {
            return false;
        }
        if let Some(other) = known.iter().find(|other| other.name == name) {
            other.st.lock().may_exist = true;
            if !destroy_session(v, other).await {
                return false;
            }
        } else if !destroy_remote(&v.url, &name).await {
            return false;
        }
        log::info(
            cat::HOST,
            format!(
                "FlareSolverr: сессия {name} закрыта для соблюдения maxSessions={}",
                v.max_sessions
            ),
        );
    }
    true
}

fn arm_idle_timer() {
    if IDLE_TIMER.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        IDLE_TIMER.store(false, Ordering::SeqCst);
        return;
    };
    handle.spawn(async {
        let period = std::time::Duration::from_secs(60);
        loop {
            tokio::time::sleep(period).await;
            close_if_idle().await;
        }
    });
}

/// Browser sessions known to this process, for the admin panel.
pub fn sessions_snapshot() -> Vec<Value> {
    let mut v: Vec<Value> = SESSIONS
        .iter()
        .map(|e| {
            let s = e.value();
            let st = s.st.lock();
            json!({
                "name": s.name,
                "host": s.host,
                "alive": st.alive,
                "cleanupPending": st.may_exist && !st.alive,
                "busy": s.gate.try_lock().is_err(),
                "lastUse": (st.last_use != DateTime::<Utc>::MIN_UTC).then_some(st.last_use),
                "consecutiveTimeouts": st.consecutive_browser_timeouts,
            })
        })
        .collect();
    v.sort_by(|a, b| a["host"].as_str().cmp(&b["host"].as_str()));
    v
}

/// Close browser sessions (all, or one host's) to free Chromium memory. Sessions with a
/// request in flight are skipped. Without `host`, orphan `crabindex-*` sessions that
/// FlareSolverr still holds are closed too. Returns (closed, busy).
pub async fn close_sessions(host: Option<&str>) -> (usize, usize) {
    let host = host.map(str::to_string);
    tokio::spawn(async move { close_sessions_inner(host.as_deref()).await })
        .await
        .unwrap_or((0, 0))
}

async fn close_sessions_inner(host: Option<&str>) -> (usize, usize) {
    let c = conf();
    let fs = &c.flaresolverr;
    if fs.url.trim().is_empty() {
        return (0, 0);
    }
    let host = host
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty());
    let (mut closed, mut busy) = (0, 0);
    let sessions: Vec<Arc<BrowserSession>> = SESSIONS.iter().map(|e| e.value().clone()).collect();
    let mut urls = vec![fs.url.clone()];
    if !fs.crawlUrl.trim().is_empty() {
        urls.push(fs.crawlUrl.clone());
    }
    urls.extend(sessions.iter().map(|session| session.solver_url.clone()));
    urls.sort();
    urls.dedup();
    for url in urls {
        let known: Vec<_> = sessions
            .iter()
            .filter(|session| {
                session.solver_url == url && host.as_deref().is_none_or(|host| host == session.host)
            })
            .collect();
        let solver = solver_gate(&url);
        let Ok(_solver_guard) = solver.try_lock() else {
            busy += known
                .iter()
                .filter(|session| session.st.lock().may_exist)
                .count()
                .max(1);
            continue;
        };
        let mut attempted = Vec::new();
        let v = View::with_url(fs, &url);
        for session in known {
            if !session.st.lock().may_exist {
                continue;
            }
            let Ok(_gate) = session.gate.try_lock() else {
                busy += 1;
                continue;
            };
            attempted.push(session.name.clone());
            if destroy_session(&v, session).await {
                closed += 1;
            }
        }
        for name in solver_session_names(&url).await {
            if !is_our_session(&name)
                || attempted.contains(&name)
                || host
                    .as_deref()
                    .is_some_and(|host| name != session_name_for(Some(host)))
            {
                continue;
            }
            if destroy_remote(&url, &name).await {
                closed += 1;
            }
        }
    }
    (closed, busy)
}

async fn list_solver_sessions(url: &str) -> Option<Vec<String>> {
    call(url, json!({ "cmd": "sessions.list" }), 15_000)
        .await
        .ok()
        .filter(|r| {
            r["status"]
                .as_str()
                .is_some_and(|status| status.eq_ignore_ascii_case("ok"))
        })
        .and_then(|r| r.get("sessions").and_then(|s| s.as_array()).cloned())
        .and_then(|names| {
            names
                .iter()
                .map(|name| name.as_str().map(str::to_owned))
                .collect()
        })
}

async fn solver_session_names(url: &str) -> Vec<String> {
    list_solver_sessions(url).await.unwrap_or_default()
}

/// FlareSolverr health for the admin panel: `GET` on the service root plus its session list.
pub async fn solver_info(url: &str) -> Value {
    if url.trim().is_empty() {
        return json!({ "url": url, "reachable": false, "error": "not configured" });
    }
    let root = url
        .trim_end_matches('/')
        .trim_end_matches("/v1")
        .to_string();
    let res = CLIENT
        .get(&root)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;
    match res {
        Ok(r) => {
            let v: Value = r.json().await.unwrap_or(Value::Null);
            json!({
                "url": url,
                "reachable": true,
                "version": val_str(v.get("version")),
                "userAgent": val_str(v.get("userAgent")),
                "message": val_str(v.get("msg")),
                "sessions": solver_session_names(url).await,
            })
        }
        Err(e) => json!({ "url": url, "reachable": false, "error": e.to_string() }),
    }
}

/// Destroy browser sessions idle for `sessionIdleMinutes` (frees Chromium memory).
pub async fn close_if_idle() {
    let c = conf();
    let fs = &c.flaresolverr;
    let mut attempted = Vec::new();
    let sessions: Vec<Arc<BrowserSession>> = SESSIONS.iter().map(|e| e.value().clone()).collect();
    for session in sessions {
        let solver = solver_gate(&session.solver_url);
        let Ok(_solver_guard) = solver.try_lock() else {
            continue;
        };
        let Ok(_gate) = session.gate.try_lock() else {
            continue;
        };
        {
            let st = session.st.lock();
            if !st.may_exist {
                continue;
            }
            if st.alive
                && fs.enable
                && (fs.sessionIdleMinutes <= 0
                    || Utc::now() < st.last_use + Duration::minutes(fs.sessionIdleMinutes as i64))
            {
                continue;
            }
        }
        if session.solver_url.trim().is_empty() {
            continue;
        }
        let v = View::with_url(fs, &session.solver_url);
        attempted.push(format!("{}\n{}", session.solver_url, session.name));
        if destroy_session(&v, &session).await {
            stats::session_closed_idle(&session.host);
            log::warn(
                cat::HOST,
                format!("FlareSolverr: сессия {} закрыта уборщиком", session.name),
            );
        }
    }
    let pending: Vec<_> = PENDING_DESTROYS
        .iter()
        .map(|entry| entry.value().clone())
        .collect();
    for (url, name) in pending {
        if attempted.contains(&format!("{url}\n{name}")) {
            continue;
        }
        let solver = solver_gate(&url);
        let Ok(_solver_guard) = solver.try_lock() else {
            continue;
        };
        if PENDING_DESTROYS.contains_key(&format!("{url}\n{name}")) {
            destroy_remote(&url, &name).await;
        }
    }
}

fn command_error(error: reqwest::Error) -> &'static str {
    let kind = error_type_name(&error);
    let reason = if error.is_timeout() {
        "FlareSolverr request timed out"
    } else {
        "empty response / unreachable"
    };
    log::error(
        cat::HOST,
        format!("FlareSolverr недоступен: {kind}: {}", error.without_url()),
    );
    reason
}

/// Keep transport timeouts distinct from immediate connection failures. The
/// solver may hit the HTTP deadline before returning its own timeout message.
async fn call(url: &str, payload: Value, timeout_ms: i64) -> Result<Value, &'static str> {
    let response = CLIENT
        .post(url)
        .header("content-type", "application/json; charset=utf-8")
        .body(payload.to_string())
        .timeout(std::time::Duration::from_millis(timeout_ms.max(1) as u64))
        .send()
        .await
        .map_err(command_error)?;
    let text = response.text().await.map_err(command_error)?;
    let problem = match serde_json::from_str::<Value>(&text) {
        Ok(v @ Value::Object(_)) => return Ok(v),
        Ok(_) => "response is not a JSON object".to_owned(),
        Err(e) => e.to_string(),
    };
    log::error(
        cat::HOST,
        format!("FlareSolverr недоступен: InvalidJson: {problem}"),
    );
    Err("empty response / unreachable")
}

mod login;

pub use login::post_form_async;

/// [`cf::ChallengeSolver`] backed by [`fetch_async`] and [`post_form_async`].
pub struct FlareSolverrSolver;

#[async_trait::async_trait]
impl cf::ChallengeSolver for FlareSolverrSolver {
    fn site_available(&self, host: &str) {
        crate::backoff::site_available(host);
    }

    fn retry_at(&self, host: &str) -> Option<DateTime<Utc>> {
        crate::backoff::retry_at(host)
    }

    fn awaiting_probe_since(&self, host: &str) -> Option<DateTime<Utc>> {
        crate::backoff::awaiting_probe_since(host)
    }

    async fn fetch(
        &self,
        url: &str,
        cookie: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
    ) -> Option<String> {
        fetch_async(url, cookie, referer, headers).await
    }

    async fn fetch_page(
        &self,
        url: &str,
        cookie: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
    ) -> Option<cf::Page> {
        fetch_with(view()?, url, cookie, referer, headers).await
    }

    async fn post_form(&self, url: &str, form: &str) -> Option<cf::BrowserPost> {
        post_form_async(url, form).await
    }

    async fn login(
        &self,
        page: cf::LoginPage,
        action: &str,
        form: &str,
    ) -> Result<cf::BrowserPost, cf::BrowserError> {
        login::submit(Some(page), action, form).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_silent_solver_counts_as_a_timeout_without_a_json_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        // The socket accepts a connection, but the server never replies.
        let error = call(&url, json!({"cmd": "request.get"}), 100)
            .await
            .unwrap_err();
        assert!(is_browser_timeout_message(error));
        drop(listener);
    }

    #[test]
    fn merge_cookies_caller_overrides_browser() {
        assert_eq!(
            merge_cookies(Some("cf_clearance=a; x=1"), Some("X=2; y=3")).as_deref(),
            Some("cf_clearance=a; x=2; y=3")
        );
        assert_eq!(merge_cookies(None, None), None);
        assert_eq!(
            merge_cookies(Some("a=1"), Some(" ")).as_deref(),
            Some("a=1")
        );
    }

    #[test]
    fn timeout_and_session_messages() {
        assert!(is_browser_timeout_message(
            "Error solving the challenge. Timeout after 60.0 seconds."
        ));
        assert!(is_browser_timeout_message(
            "HTTPConnectionPool(host='localhost'): Read timed out."
        ));
        assert!(!is_session_broken_message("Session timeout after 60 s"));
        assert!(is_session_broken_message("Session not found"));
        assert!(is_session_broken_message("Error: Error solving the challenge. Message: tab crashed\n  (Session info: chrome=152.0.7977.82)"));
        assert!(is_session_broken_message(
            "unknown error: session deleted because of page crash"
        ));
        assert!(!is_session_broken_message("challenge html in solution"));
        assert!(!is_browser_timeout_message(""));
    }

    #[test]
    fn parse_cookies_skips_bad_parts() {
        let v = parse_cookies(Some("a=1; =x; b ; c= 3 "));
        assert_eq!(
            v,
            vec![
                json!({"name":"a","value":"1"}),
                json!({"name":"c","value":"3"})
            ]
        );
    }
}
