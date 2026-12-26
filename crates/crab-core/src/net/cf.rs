// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Cloudflare integration points.
//!
//! Core keeps the cheap, pure parts (challenge detection, "guarded host" bookkeeping,
//! crawl lane flag). The browser/FlareSolverr + cffetch implementation lives in
//! `crab-cloudflare` and is plugged in with [`register_solver`].

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use dashmap::DashMap;
use once_cell::sync::{Lazy, OnceCell};
use std::future::Future;
use std::sync::Arc;

use crate::conf;
use crate::log::{self, cat};

/// A real HTTP refusal must survive the browser boundary. Only a missing
/// result means the solver could not determine the page's status.
pub enum Page {
    Html(String),
    Refused {
        status: u16,
        retry_after: Option<String>,
    },
}

impl Page {
    pub fn into_body(self) -> Option<String> {
        match self {
            Self::Html(body) => Some(body),
            Self::Refused { .. } => None,
        }
    }
}

/// Result of a form POST made inside the browser: page after redirects and the
/// browser's cookies for the host (login flows read `uid` / `pass` / session cookies).
#[derive(Clone, Debug, Default)]
pub struct BrowserPost {
    pub status: u16,
    pub body: String,
    pub cookies: Vec<(String, String)>,
}

/// Check the ordinary login form in the same session before sending credentials.
pub struct LoginPage {
    pub url: String,
    pub accepts: fn(&str) -> bool,
}

/// Never pass the solver's raw login error to the panel. It can echo the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserError {
    Disabled,
    Paused,
    Unreachable,
    Timeout,
    ChallengeTimeout,
    Challenge,
    Http(u16),
    Limited {
        status: u16,
        until: Option<DateTime<Utc>>,
    },
    InvalidPage,
    TabCrashed,
    SessionBroken,
    Failed,
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "FlareSolverr disabled",
            Self::Paused => "source paused",
            Self::Unreachable => "FlareSolverr unreachable",
            Self::Timeout => "FlareSolverr request timed out",
            Self::ChallengeTimeout => "site challenge timed out",
            Self::Challenge => "site challenge not completed",
            Self::Http(status) | Self::Limited { status, .. } => return write!(f, "HTTP {status}"),
            Self::InvalidPage => "unexpected login page",
            Self::TabCrashed => "browser tab crashed",
            Self::SessionBroken => "browser session unavailable",
            Self::Failed => "browser request failed",
        })
    }
}

#[async_trait]
pub trait ChallengeSolver: Send + Sync {
    /// A normal HTTP response arrived without using a browser.
    fn site_available(&self, _host: &str) {}

    /// Earliest retry during an existing host pause. Reading it never starts a probe.
    fn retry_at(&self, _host: &str) -> Option<DateTime<Utc>> {
        None
    }

    /// An expired browser deadline still awaiting its first real request.
    /// Inspecting it must not reserve a request or reset any limits.
    fn awaiting_probe_since(&self, _host: &str) -> Option<DateTime<Utc>> {
        None
    }

    /// Fetch a page through the browser / cffetch fast path. `None` when it failed.
    async fn fetch(
        &self,
        url: &str,
        cookie: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
    ) -> Option<String>;

    /// Existing solvers that expose bodies only may keep implementing fetch.
    async fn fetch_page(
        &self,
        url: &str,
        cookie: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
    ) -> Option<Page> {
        self.fetch(url, cookie, referer, headers)
            .await
            .map(Page::Html)
    }

    /// POST an `application/x-www-form-urlencoded` body from the host's browser session.
    async fn post_form(&self, _url: &str, _form: &str) -> Option<BrowserPost> {
        None
    }

    /// Solvers without a form check must not fall back to a blind POST.
    async fn login(
        &self,
        _page: LoginPage,
        _action: &str,
        _form: &str,
    ) -> Result<BrowserPost, BrowserError> {
        Err(BrowserError::Disabled)
    }
}

static SOLVER: OnceCell<Arc<dyn ChallengeSolver>> = OnceCell::new();

pub fn register_solver(s: Arc<dyn ChallengeSolver>) {
    let _ = SOLVER.set(s);
}

tokio::task_local! {
    static CRAWL_LANE: bool;
}

/// Run `fut` in the crawl lane (FlareSolverr `crawlUrl`).
pub async fn with_crawl_lane<F: Future>(fut: F) -> F::Output {
    CRAWL_LANE.scope(true, fut).await
}

pub fn is_crawl_lane() -> bool {
    CRAWL_LANE.try_with(|v| *v).unwrap_or(false)
}

/// Runtime switch from the admin panel: stops browser use until unpaused or restart,
/// without touching `flaresolverr.enable` in the config.
static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_paused(v: bool) {
    PAUSED.store(v, std::sync::atomic::Ordering::SeqCst);
}

pub fn is_paused() -> bool {
    PAUSED.load(std::sync::atomic::Ordering::SeqCst)
}

fn solver_enabled() -> bool {
    let c = conf();
    c.flaresolverr.enable && !c.flaresolverr.url.trim().is_empty() && !is_paused()
}

// HTTP deadlines set by the tracker must also stop queued browser commands
// and scheduled warmups. The Atom client has its own independent deadline.
static SITE_PAUSES: Lazy<DashMap<url::Origin, DateTime<Utc>>> = Lazy::new(DashMap::new);

pub fn defer_site(url: &str, until: DateTime<Utc>) -> DateTime<Utc> {
    let Ok(url) = url::Url::parse(url) else {
        return until;
    };
    let now = Utc::now();
    SITE_PAUSES.retain(|_, deadline| *deadline > now);
    let mut entry = SITE_PAUSES.entry(url.origin()).or_insert(until);
    *entry = until.max(*entry);
    *entry
}

fn deadline(url: &url::Url) -> Option<DateTime<Utc>> {
    SITE_PAUSES
        .get(&url.origin())
        .map(|v| *v)
        .filter(|at| *at > Utc::now())
}

/// Check a site-directed delay independently of the browser's own probe.
pub fn site_paused(url: &str) -> bool {
    !SITE_PAUSES.is_empty() && url::Url::parse(url).is_ok_and(|u| deadline(&u).is_some())
}

pub fn retry_at(url: &str) -> Option<DateTime<Utc>> {
    let url = url::Url::parse(url).ok()?;
    let site = deadline(&url);
    if !solver_enabled() {
        return site;
    }
    site.max(
        SOLVER
            .get()
            .and_then(|solver| solver.retry_at(url.host_str()?)),
    )
}

/// Let a tracker give fresh listings first use of a recovered source.
pub fn awaiting_probe_since(url: &str) -> Option<DateTime<Utc>> {
    if !solver_enabled() {
        return None;
    }
    let url = url::Url::parse(url).ok()?;
    SOLVER.get()?.awaiting_probe_since(url.host_str()?)
}

/// 403/503 with `cf-mitigated` header.
pub fn is_challenge(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    (status == 403 || status == 503) && headers.contains_key("cf-mitigated")
}

/// Cloudflare interstitial markup (not the jsd/main.js embedded on normal pages).
pub fn is_challenge_body(body: &str) -> bool {
    if body.is_empty() || body.len() > 200_000 {
        return false;
    }
    let l = body.to_lowercase();
    l.contains("cf-browser-verification")
        || l.contains("cf_chl_opt")
        || l.contains("just a moment")
        || l.contains("один момент")
        || l.contains("orchestrate/chl_page")
        || l.split("challenge-platform/h/").skip(1).any(|path| {
            !path
                .split_once('/')
                .is_some_and(|(_, rest)| rest.starts_with("scripts/jsd/"))
        })
}

struct GuardState {
    since: DateTime<Utc>,
    last_probe: DateTime<Utc>,
}

static GUARDED: Lazy<DashMap<String, GuardState>> = Lazy::new(DashMap::new);

pub fn is_guarded(host: &str) -> bool {
    if !solver_enabled() || host.trim().is_empty() || SOLVER.get().is_none() {
        return false;
    }
    let key = host.to_ascii_lowercase();
    let c = conf();
    let now = Utc::now();
    let mut expired = false;
    let res = match GUARDED.get_mut(&key) {
        None => false,
        Some(mut st) => {
            if now > st.since + Duration::hours(c.flaresolverr.guardedHours as i64) {
                expired = true;
                false
            } else if now > st.last_probe + Duration::minutes(c.flaresolverr.recheckMinutes as i64)
            {
                st.last_probe = now;
                false
            } else {
                true
            }
        }
    };
    if expired {
        GUARDED.remove(&key);
    }
    res
}

pub fn unguard(host: &str) {
    if host.trim().is_empty() {
        return;
    }
    if let Some(solver) = SOLVER.get() {
        solver.site_available(host);
    }
    if GUARDED.remove(&host.to_ascii_lowercase()).is_some() {
        log::info(
            cat::HOST,
            format!("{host} отвечает обычному клиенту, браузер больше не нужен"),
        );
    }
}

pub fn mark_guarded(host: &str) {
    if host.trim().is_empty() {
        return;
    }
    let now = Utc::now();
    let key = host.to_ascii_lowercase();
    if let Some(mut st) = GUARDED.get_mut(&key) {
        st.since = now;
        st.last_probe = now;
        return;
    }
    GUARDED.insert(
        key,
        GuardState {
            since: now,
            last_probe: now,
        },
    );
    log::warn(
        cat::HOST,
        format!("{host} закрыт проверкой Cloudflare, переходим на браузер"),
    );
}

/// Guarded hosts snapshot (diagnostics): (host, since).
pub fn guarded_hosts() -> Vec<(String, DateTime<Utc>)> {
    GUARDED.iter().map(|e| (e.key().clone(), e.since)).collect()
}

/// Fetch via registered solver (browser). `None` when disabled / not registered / failed.
pub async fn fetch(
    url: &str,
    cookie: Option<&str>,
    referer: Option<&str>,
    headers: &[(String, String)],
) -> Option<String> {
    fetch_page(url, cookie, referer, headers).await?.into_body()
}

pub(super) async fn fetch_page(
    url: &str,
    cookie: Option<&str>,
    referer: Option<&str>,
    headers: &[(String, String)],
) -> Option<Page> {
    if !solver_enabled() {
        return None;
    }
    SOLVER
        .get()?
        .fetch_page(url, cookie, referer, headers)
        .await
        .filter(|page| !matches!(page, Page::Html(body) if body.trim().is_empty()))
}

/// Form POST via the registered solver (browser), for logins behind Cloudflare.
/// `None` when disabled / not registered / the browser failed.
pub async fn post_form(url: &str, form: &str) -> Option<BrowserPost> {
    if !solver_enabled() {
        return None;
    }
    let s = SOLVER.get()?.clone();
    s.post_form(url, form).await
}

pub async fn login(page: LoginPage, action: &str, form: &str) -> Result<BrowserPost, BrowserError> {
    if is_paused() || retry_at(action).is_some() {
        return Err(BrowserError::Paused);
    }
    if !solver_enabled() {
        return Err(BrowserError::Disabled);
    }
    let solver = SOLVER.get().ok_or(BrowserError::Disabled)?;
    solver.login(page, action, form).await
}
