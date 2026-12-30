// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Kinozal: public RSS or HTML for fresh releases, authenticated HTML for the archive,
//! info hashes from `get_srv_details.php`. Task map: category → year arg → pages.

mod batch;
pub mod categories;
mod login;
pub mod parser;
mod quota;
mod rss;
mod source;

pub use login::{cookie_from_set_cookies, extract_cookie_value, login_checker};
pub use quota::last_quota;
pub use rss::{endpoint as feed_url, hash_queue_status, HashQueueStatus};
pub use source::last_http_refusal;

use crab_core::trackers::parse_status::ListingAttempt;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::any;
use axum::Router;
use chrono::{DateTime, Datelike, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use tokio_util::sync::CancellationToken;

use crab_core::conf;
use crab_core::config::TrackerSettings;
use crab_core::models::{NestedTaskMap, TaskParse};
use crab_core::net::{self, cf, Req};
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, cycle, LatestLock, ParseLock, WorkFlag};

use self::batch::Batch;
use self::login::{cookie_header, login_for_job};
use crate::common::{self, q_i32};

pub const TRACKER_NAME: &str = "kinozal";
pub const ALTERNATE_HOST: &str = "https://kinozal.jumpingcrab.com";
const TASK_PARSE_PATH: &str = "Data/temp/kinozal_taskParse.json";
// Kinozal's category selector uses 0 for the unfiltered recent listings.
const ALL_CATEGORIES: &str = "0";
const FRESH_INTERVAL: chrono::TimeDelta = chrono::TimeDelta::minutes(15);

const STALE_RECYCLE_AFTER: i32 = 3;
const STALE_RETRY_DELAY_MS: u64 = 3000;
const STALE_MAX_RETRIES: i32 = 3;
const FIRST_MAP_YEAR: i32 = 1990;

// The map needs one listing per category and year. At three requests per
// minute, throttling alone takes over five hours. Keep the original two
// hours for responses, disk I/O and yielding to the fresh parser.
fn map_time_budget(year: i32, settings: &TrackerSettings) -> Duration {
    let years = (year - FIRST_MAP_YEAR + 1).max(0) as u32;
    let listings = years * categories::MAP.len() as u32;
    let spacing = Duration::from_millis(settings.parse_delay() as u64);
    Duration::from_secs(2 * 60 * 60) + spacing * listings
}

static TASK_PARSE: Lazy<Mutex<NestedTaskMap>> = Lazy::new(|| {
    Mutex::new(trackers::read_json_file::<NestedTaskMap>(TASK_PARSE_PATH).unwrap_or_default())
});

// A fresh parse holds the turn for its entire batch. The archive releases it
// after each listing or hash, including when a request fails or is cancelled.
static PARSER_TURN: AsyncMutex<()> = AsyncMutex::const_new(());
static CONSECUTIVE_STALES: AtomicI32 = AtomicI32::new(0);

static PARSE_LOCK: ParseLock = ParseLock::new();
/// Shared by ParseAllTask and UpdateTasksParse (they never run together).
static CLUSTER: WorkFlag = WorkFlag::new();
static PARSE_LATEST_LOCK: LatestLock = LatestLock::new();

/// Url → torrent id for FileDB matching (`details.php?id=`, never `userdetails.php`).
pub fn url_id(url: &str) -> i32 {
    parser::try_get_details_id(url).unwrap_or(0)
}

fn persist_task_parse() {
    common::persist(TASK_PARSE_PATH, &*TASK_PARSE.lock());
}

fn tracker_host() -> String {
    url::Url::parse(&conf().Kinozal.host)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_else(|| "kinozal.guru".into())
}

fn note_valid_browse() {
    CONSECUTIVE_STALES.store(0, Ordering::SeqCst);
}

async fn note_stale_browse(ct: &CancellationToken) -> Result<(), trackers::Cancelled> {
    let n = CONSECUTIVE_STALES.fetch_add(1, Ordering::SeqCst) + 1;
    if n < STALE_RECYCLE_AFTER {
        return Ok(());
    }
    CONSECUTIVE_STALES.store(0, Ordering::SeqCst);
    parser_log::write(
        TRACKER_NAME,
        "recycle FlareSolverr session after consecutive stale shells",
    );
    ct.run_until_cancelled(common::recycle_session(&tracker_host()))
        .await
        .ok_or(trackers::Cancelled)
}

/// The request and any later invalidation must refer to the same cookie
/// and site, even when the panel changes the configuration mid-request.
struct BrowseSession<'a> {
    settings: &'a TrackerSettings,
    cookie: Option<Arc<str>>,
}

impl<'a> BrowseSession<'a> {
    fn new(settings: &'a TrackerSettings) -> Self {
        Self {
            settings,
            cookie: cookie_header(settings),
        }
    }
}

fn recent_listing(cat: &str, page: i32, arg: Option<&str>) -> bool {
    cat == ALL_CATEGORIES && page == 0 && arg.is_none()
}

fn browse_url(host: &str, cat: &str, page: i32, arg: Option<&str>) -> String {
    let host = host.trim_end_matches('/');
    if recent_listing(cat, page, arg) {
        return format!("{host}/browse.php");
    }
    format!(
        "{host}/browse.php?c={cat}&page={page}{}",
        arg.unwrap_or_default()
    )
}

async fn get_browse_html(
    session: &BrowseSession<'_>,
    browse_url: &str,
    ct: &CancellationToken,
) -> anyhow::Result<Option<String>> {
    trackers::check(ct)?;
    source::ensure_ready(browse_url).map_err(anyhow::Error::msg)?;
    let settings = session.settings;
    trackers::throttle(TRACKER_NAME, settings.parse_delay(), ct).await?;
    trackers::check(ct)?;
    source::ensure_ready(browse_url).map_err(anyhow::Error::msg)?;
    login::check_settings(settings).map_err(anyhow::Error::msg)?;
    let req = Req::new()
        .cp1251()
        .cookie_opt(session.cookie.as_deref())
        .useproxy(settings.useproxy)
        .cancel(ct);
    trackers::note_request(TRACKER_NAME);
    let (body, response) = net::http::base_get(browse_url, &req).await;
    trackers::check(ct)?;
    if let Some(reason) = source::note_limit(browse_url, response.status, &response.headers) {
        anyhow::bail!(reason);
    }
    login::check_settings(settings).map_err(anyhow::Error::msg)?;
    if response.verification_failed {
        let error = trackers::login_status::SITE_VERIFICATION;
        trackers::login_status::report(TRACKER_NAME, Err(error.into()));
        anyhow::bail!(error);
    }
    if matches!(response.status, 401 | 403) {
        parser_log::write(
            TRACKER_NAME,
            format!("browse refused HTTP {}: {browse_url}", response.status),
        );
        anyhow::bail!("browse refused HTTP {}", response.status);
    }
    if settings.cookie_opt().is_some() && parser::is_login_wall(body.as_deref()) {
        let error = "cookie rejected by Kinozal";
        trackers::login_status::report(TRACKER_NAME, Err(error.into()));
        anyhow::bail!(error);
    }
    if body.as_deref().is_some_and(parser::is_logged_in)
        && trackers::login_status::get(TRACKER_NAME).is_none_or(|status| !status.ok)
    {
        trackers::login_status::report(TRACKER_NAME, Ok(()));
    }
    Ok(body)
}

async fn get_browse_html_retrying_transient(
    session: &BrowseSession<'_>,
    browse_url: &str,
    ct: &CancellationToken,
) -> anyhow::Result<Option<String>> {
    let html = get_browse_html(session, browse_url, ct).await?;
    trackers::check(ct)?;
    if !parser::is_transient_browse_failure(html.as_deref()) {
        return Ok(html);
    }
    trackers::sleep(1500, ct).await?;
    get_browse_html(session, browse_url, ct).await
}

#[derive(Default)]
struct HashStats {
    cached: usize,
    missing: usize,
    first_error: Option<String>,
    pause: Option<String>,
    repeated: Option<(u64, usize)>,
}

enum HashError {
    Missing {
        reason: String,
        fingerprint: Option<u64>,
    },
    SessionExpired,
    Unavailable(String),
}

fn rejected_session(settings: &TrackerSettings, cookie: &Arc<str>) -> HashError {
    if settings.cookie_opt().is_some() {
        let reason = "cookie rejected by Kinozal";
        trackers::login_status::report(TRACKER_NAME, Err(reason.into()));
        return HashError::Unavailable(reason.into());
    }
    login::forget_cookie(Some(cookie));
    trackers::login_status::report(TRACKER_NAME, Err("login required".into()));
    HashError::SessionExpired
}

impl HashStats {
    fn missing_hash(&mut self, id: i32, reason: String, fingerprint: Option<u64>) {
        self.missing += 1;
        self.first_error
            .get_or_insert_with(|| format!("id={id} {reason}"));
        // A missing file is local to one release. An identical, unrecognised
        // response for several releases can affect the entire account.
        self.repeated = fingerprint.map(|key| {
            let count = self
                .repeated
                .filter(|(prev, _)| *prev == key)
                .map_or(1, |(_, n)| n + 1);
            if count >= 3 {
                self.pause = Some(format!("id={id} repeated={count} {reason}"));
            }
            (key, count)
        });
    }
}

async fn get_details(
    settings: &TrackerSettings,
    url: &str,
    req: &Req,
    cookie: &Arc<str>,
    ct: &CancellationToken,
) -> Result<(Option<String>, u16), HashError> {
    trackers::throttle(TRACKER_NAME, settings.parse_delay(), ct)
        .await
        .map_err(|_| HashError::Unavailable("cancelled".into()))?;
    if ct.is_cancelled() || source::retry_at(url).is_some() {
        return Err(HashError::Unavailable("source paused".into()));
    }
    login::check_settings(settings).map_err(|s| HashError::Unavailable(s.into()))?;
    trackers::note_request(TRACKER_NAME);
    let (body, response) = net::http::base_get(url, req).await;
    if let Some(reason) = source::note_limit(url, response.status, &response.headers) {
        return Err(HashError::Unavailable(reason));
    }
    login::check_settings(settings).map_err(|s| HashError::Unavailable(s.into()))?;
    if ct.is_cancelled() {
        return Err(HashError::Unavailable("cancelled".into()));
    }
    if response.verification_failed {
        let error = trackers::login_status::SITE_VERIFICATION;
        trackers::login_status::report(TRACKER_NAME, Err(error.into()));
        return Err(HashError::Unavailable(error.into()));
    }
    if matches!(response.status, 401 | 403) {
        return Err(HashError::Unavailable(format!("HTTP {}", response.status)));
    }
    if let Some(limit) = body.as_deref().and_then(parser::daily_limit) {
        return Err(HashError::Unavailable(quota::pause(&settings.host, limit)));
    }
    if response.status == 200 && parser::is_login_wall(body.as_deref()) {
        let html = body.as_deref().unwrap_or_default();
        if login::login_form(html)
            && !matches!(
                parser::hash_failure_kind(html),
                "refused" | "ajax-required" | "not-found"
            )
        {
            return Err(rejected_session(settings, cookie));
        }
        // A stray login link or a truncated page is not enough to resend a password.
        return Err(HashError::Unavailable(
            "could not verify Kinozal session".into(),
        ));
    }
    Ok((body, response.status))
}

async fn fetch_hash(
    settings: &TrackerSettings,
    id: i32,
    cat: &str,
    page: i32,
    arg: Option<&str>,
    ct: &CancellationToken,
) -> Result<String, HashError> {
    login::check_settings(settings).map_err(|s| HashError::Unavailable(s.into()))?;
    let host = settings.host.trim_end_matches('/');
    if let Some(reason) = quota::blocked(host, arg.is_some()) {
        return Err(HashError::Unavailable(reason));
    }
    let url = format!("{host}/get_srv_details.php?id={id}&action=2");
    let details_url = parser::details_url(host, id);
    let cookie = cookie_header(settings).ok_or(HashError::SessionExpired)?;
    let req = Req::new()
        .cp1251()
        .cookie(cookie.as_ref())
        .useproxy(settings.useproxy)
        .cancel(ct);
    let ajax = req
        .clone()
        .referer(&details_url)
        .header("X-Requested-With", "XMLHttpRequest");

    let mut retried = false;
    loop {
        let (body, status) = get_details(settings, &url, &ajax, &cookie, ct).await?;
        let html = body.as_deref();
        if status == 200 {
            if let Some(hash) = parser::parse_info_hash(html) {
                source::hash_received(host);
                quota::recovered(host);
                return Ok(hash);
            }
        }
        let transient = status >= 500
            || (status == 200
                && (parser::is_transient_browse_failure(html)
                    || parser::is_valid_browse_page(html)));
        if transient && !retried && source::retry_at(&url).is_none() {
            retried = true;
            trackers::sleep(1500, ct)
                .await
                .map_err(|_| HashError::Unavailable("cancelled".into()))?;
            continue;
        }
        let body = html.unwrap_or_default();
        let kind = parser::hash_failure_kind(body);
        let reason = format!("status={status} bytes={} kind={kind}", body.len());
        if transient || source::retry_at(&url).is_some() {
            return Err(HashError::Unavailable(reason));
        }
        if status == 200 && kind == "login" {
            if parser::is_logged_in(body) {
                return Err(HashError::Unavailable(reason));
            }
            return Err(rejected_session(settings, &cookie));
        }
        if matches!(kind, "refused" | "ajax-required") {
            return Err(HashError::Unavailable(reason));
        }
        if status != 200 || kind == "not-found" {
            return Err(HashError::Missing {
                reason,
                fingerprint: None,
            });
        }

        let listing = browse_url(host, cat, page, arg);
        let details = req.referer(listing);
        let (page, page_status) =
            get_details(settings, &details_url, &details, &cookie, ct).await?;
        let control = match page.as_deref() {
            Some(html) if page_status == 200 => match parser::release_hash(html, host, id) {
                Ok(hash) => {
                    source::hash_received(host);
                    quota::recovered(host);
                    return Ok(hash);
                }
                Err(issue) => issue,
            },
            _ => "no-response",
        };
        let shape = parser::hash_reply_shape(body);
        let reason = format!("{reason} details={page_status} control={control} {shape}");
        if page_status >= 500
            || source::retry_at(&url).is_some()
            || (page_status == 200 && parser::is_transient_browse_failure(page.as_deref()))
        {
            return Err(HashError::Unavailable(reason));
        }
        let mut fingerprint = DefaultHasher::new();
        body.hash(&mut fingerprint);
        return Err(HashError::Missing {
            reason,
            fingerprint: Some(fingerprint.finish()),
        });
    }
}

async fn read_listing(
    cat: &str,
    page: i32,
    arg: Option<&str>,
    ct: &CancellationToken,
) -> anyhow::Result<Option<Vec<parser::ListingRow>>> {
    trackers::check(ct)?;
    login_for_job(ct).await?;
    let attempt = ListingAttempt::new(TRACKER_NAME, Some(ct));

    let c = conf();
    let session = BrowseSession::new(&c.Kinozal);
    let browse_url = browse_url(&c.Kinozal.host, cat, page, arg);
    let mut html = get_browse_html_retrying_transient(&session, &browse_url, ct).await?;
    let diag = |h: &Option<String>| parser::format_browse_diag(h.as_deref());

    if parser::is_transient_browse_failure(html.as_deref()) {
        parser_log::write(
            TRACKER_NAME,
            format!("browse transient failure, skip login: {browse_url}"),
        );
        anyhow::ensure!(source::retry_at(&browse_url).is_none(), "source paused");
        return Ok(None);
    }

    let empty_here = |h: &Option<String>| {
        parser::is_empty_search_result(h.as_deref())
            && !parser::browse_filters_mismatch(h.as_deref(), cat, arg)
    };
    if empty_here(&html) {
        // page=0 can be a leftover empty-search tab; year tails are really empty.
        if page == 0 {
            let mut retry = 0;
            while empty_here(&html) && retry < 2 {
                trackers::sleep(STALE_RETRY_DELAY_MS, ct).await?;
                html = get_browse_html(&session, &browse_url, ct).await?;
                retry += 1;
            }
        }
        if empty_here(&html) {
            parser_log::write(
                TRACKER_NAME,
                format!("browse empty search: {browse_url} {}", diag(&html)),
            );
            note_valid_browse();
            attempt.finish(true);
            return Ok(Some(Vec::new()));
        }
    }

    let mut retry = 0;
    while (parser::is_stale_listing_html(html.as_deref())
        || parser::browse_filters_mismatch(html.as_deref(), cat, arg))
        && retry < STALE_MAX_RETRIES
    {
        trackers::sleep(STALE_RETRY_DELAY_MS, ct).await?;
        html = get_browse_html(&session, &browse_url, ct).await?;
        retry += 1;
    }

    if parser::is_stale_listing_html(html.as_deref())
        || parser::is_transient_browse_failure(html.as_deref())
    {
        parser_log::write(
            TRACKER_NAME,
            format!("browse stale/empty shell: {browse_url} {}", diag(&html)),
        );
        note_stale_browse(ct).await?;
        return Ok(None);
    }

    if parser::browse_filters_mismatch(html.as_deref(), cat, arg) {
        parser_log::write(
            TRACKER_NAME,
            format!("browse filter mismatch: {browse_url} {}", diag(&html)),
        );
        note_stale_browse(ct).await?;
        return Ok(None);
    }

    if parser::is_empty_search_result(html.as_deref()) {
        parser_log::write(
            TRACKER_NAME,
            format!("browse empty search: {browse_url} {}", diag(&html)),
        );
        note_valid_browse();
        attempt.finish(true);
        return Ok(Some(Vec::new()));
    }

    note_valid_browse();

    let logged_in = html.as_deref().map(parser::is_logged_in).unwrap_or(false);
    if parser::is_login_wall(html.as_deref())
        || (parser::is_valid_browse_page(html.as_deref()) && !logged_in)
    {
        login::forget_cookie(session.cookie.as_ref());
        login_for_job(ct).await?;

        let renewed = BrowseSession::new(&c.Kinozal);
        html = get_browse_html_retrying_transient(&renewed, &browse_url, ct).await?;
        if parser::browse_filters_mismatch(html.as_deref(), cat, arg) {
            parser_log::write(
                TRACKER_NAME,
                format!("browse filter mismatch: {browse_url} {}", diag(&html)),
            );
            note_stale_browse(ct).await?;
            return Ok(None);
        }
        if parser::is_empty_search_result(html.as_deref()) {
            parser_log::write(
                TRACKER_NAME,
                format!("browse empty search: {browse_url} {}", diag(&html)),
            );
            note_valid_browse();
            attempt.finish(true);
            return Ok(Some(Vec::new()));
        }
        anyhow::ensure!(
            !parser::is_login_wall(html.as_deref())
                && !html
                    .as_deref()
                    .is_some_and(|body| parser::is_valid_browse_page(Some(body))
                        && !parser::is_logged_in(body)),
            "login required after retry"
        );
        let stale = parser::is_stale_listing_html(html.as_deref());
        if parser::is_transient_browse_failure(html.as_deref())
            || stale
            || !parser::is_valid_browse_page(html.as_deref())
        {
            if stale {
                note_stale_browse(ct).await?;
            }
            return Ok(None);
        }
    } else if !parser::is_valid_browse_page(html.as_deref()) {
        return Ok(None);
    }

    let html = html.unwrap_or_default();
    let category = (!recent_listing(cat, page, arg)).then_some(cat);
    let (torrents, skipped_links) = parser::parse_rows(&html, category);
    let listing_href_count = parser::count_torrent_listing_links(Some(&html));
    if listing_href_count > skipped_links && torrents.is_empty() {
        parser_log::write(
            TRACKER_NAME,
            format!("parse yielded 0 from {listing_href_count} listing hrefs: {browse_url}"),
        );
        return Ok(None);
    }

    attempt.finish(true);
    Ok(Some(torrents))
}

async fn parse_page(
    cat: &str,
    page: i32,
    arg: Option<&str>,
    ct: &CancellationToken,
) -> anyhow::Result<bool> {
    let listing = {
        let _turn = archive_turn(ct).await?;
        if let Some(reason) = quota::blocked(&conf().Kinozal.host, true) {
            anyhow::bail!("details unavailable: {reason}");
        }
        read_listing(cat, page, arg, ct).await?
    };
    let Some(rows) = listing else {
        return Ok(false);
    };
    let mut batch = Batch::default();
    batch.add(cat, rows, ct).await;
    batch.resolve(page, arg, ct).await?;
    let complete = batch.results().all(|(_, ok)| ok);
    Ok(complete)
}

pub async fn parse(page: i32) -> String {
    parse_response(page).await.1
}

async fn parse_response(page: i32) -> (StatusCode, String) {
    let mut status = StatusCode::OK;
    let body = trackers::run_parse(TRACKER_NAME, &PARSE_LOCK, || async {
        let ct = trackers::app_stopping();
        let Some(_turn) = ct.run_until_cancelled(PARSER_TURN.lock()).await else {
            status = StatusCode::SERVICE_UNAVAILABLE;
            return trackers::Cancelled.to_string();
        };
        let start = Instant::now();
        let config = conf();
        let settings = &config.Kinozal;
        let mut fresh = None;
        if page == 0 {
            if source::site_paused(&settings.host) {
                let reason =
                    listing_blocked(settings).unwrap_or_else(|| trackers::PAUSED_RESULT.to_owned());
                trackers::log_parse_skipped(TRACKER_NAME, &reason);
                return reason;
            }
            let mut queue = match rss::FreshQueue::load(settings) {
                Ok(queue) => queue,
                Err(error) => {
                    let (code, message) = html_error(error);
                    status = code;
                    return message;
                }
            };
            if let Some((code, message)) = rss::start_fresh(settings, &mut queue, &ct).await {
                status = code;
                return message;
            }
            fresh = Some(queue);
        }
        if let Some(reason) = listing_blocked(settings) {
            trackers::log_parse_skipped(TRACKER_NAME, &reason);
            return reason;
        }
        if page != 0 {
            if let Some(until) = fresh_priority_until(settings) {
                let reason = format!("paused (fresh releases first until {until})");
                trackers::log_parse_skipped(TRACKER_NAME, &reason);
                return reason;
            }
        }
        let (code, message) = parse_html(settings, page, fresh, &ct, start).await;
        status = code;
        message
    })
    .await;
    (status, body)
}

fn html_error(error: anyhow::Error) -> (StatusCode, String) {
    parser_log::write(TRACKER_NAME, error.to_string());
    (StatusCode::SERVICE_UNAVAILABLE, format!("error: {error}"))
}

async fn parse_html(
    settings: &TrackerSettings,
    page: i32,
    mut fresh: Option<rss::FreshQueue>,
    ct: &CancellationToken,
    start: Instant,
) -> (StatusCode, String) {
    // Keep the mixed listing even if the opening hash emptied the queue
    // and cleared the HTTP pause. Never spend the recovery turn on 25 sections.
    let recent = page == 0
        && (fresh
            .as_ref()
            .is_some_and(rss::FreshQueue::needs_mixed_listing)
            || source::needs_fresh(&settings.host)
            || cf::awaiting_probe_since(&settings.host).is_some());
    let cats: Vec<_> = if recent {
        vec![ALL_CATEGORIES]
    } else {
        categories::ids().collect()
    };
    let mut batch = Batch::default();
    let mut results = HashMap::new();
    parser_log::write(
        TRACKER_NAME,
        format!("Starting parse page={page}, recent={recent}"),
    );

    // A refusal stops requests immediately. Always report the sections
    // already committed, even when a subsequent listing or hash failed.
    let outcome = async {
        for &cat in &cats {
            let listing = read_listing(cat, page, None, ct)
                .await
                .map_err(|error| anyhow::anyhow!("{cat} - {page} / {error}"))?;
            let Some(rows) = listing else {
                results.insert(cat, false);
                continue;
            };
            batch.add(cat, rows, ct).await;
            if let Some(queue) = &mut fresh {
                batch.checkpoint(settings, queue)?;
            }
        }
        if let Some(queue) = &mut fresh {
            return queue.finish_html(settings, ct, start).await;
        }
        batch.resolve(page, None, ct).await?;
        Ok((StatusCode::OK, String::new()))
    }
    .await;
    let (mut status, mut log) = outcome.unwrap_or_else(html_error);
    if !log.is_empty() {
        log.push('\n');
    }
    results.extend(batch.results());
    let mut succeeded = 0;
    for &cat in &cats {
        match results.get(cat) {
            Some(true) => {
                succeeded += 1;
                log.push_str(&format!("{cat} - {page}\n"));
            }
            Some(false) => {
                if status == StatusCode::OK {
                    status = StatusCode::BAD_GATEWAY;
                }
                log.push_str(&format!("{cat} - {page} / False\n"));
            }
            None => {}
        }
    }
    parser_log::write(
        TRACKER_NAME,
        format!(
            "Parse finished: {succeeded}/{} categories processed in {}s",
            cats.len(),
            common::took(start)
        ),
    );
    if page == 0 && status.is_success() {
        source::fresh_finished(&settings.host);
    }
    (status, log)
}

fn listing_retry_at(settings: &TrackerSettings) -> Option<DateTime<Utc>> {
    source::retry_at(&settings.host).max(login::retry_at(settings))
}

fn listing_blocked(settings: &TrackerSettings) -> Option<String> {
    if let Some(until) = listing_retry_at(settings) {
        return Some(format!(
            "{} (source paused until {until})",
            trackers::PAUSED_RESULT
        ));
    }
    if login::LOGIN_SEMAPHORE.available_permits() == 0 && cookie_header(settings).is_none() {
        return Some(trackers::WORK_RESULT.into());
    }
    None
}

fn fresh_priority_until(settings: &TrackerSettings) -> Option<DateTime<Utc>> {
    // Reserve at most one standard cron interval. Installations without
    // a scheduled fresh parse must still be able to resume their archive.
    cf::awaiting_probe_since(&settings.host)
        .and_then(|since| since.checked_add_signed(FRESH_INTERVAL))
        .filter(|until| *until > Utc::now())
        .max(source::fresh_until(&settings.host))
        .max(rss::archive_retry_at(settings))
}

fn archive_listing_retry_at(settings: &TrackerSettings) -> Option<DateTime<Utc>> {
    listing_retry_at(settings).max(fresh_priority_until(settings))
}

#[derive(Debug)]
struct ArchivePaused;

impl std::fmt::Display for ArchivePaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(trackers::PAUSED_RESULT)
    }
}

impl std::error::Error for ArchivePaused {}

/// Recheck after waiting. A fresh batch may have left more work for its next
/// turn. Stopping here must not count as an attempt on the interrupted page.
async fn archive_turn(ct: &CancellationToken) -> anyhow::Result<MutexGuard<'static, ()>> {
    // Leave the turn free during the inter-request delay. A fresh parse
    // arriving while we throttle can take it immediately.
    trackers::yield_to_hourly_parse_and_throttle(
        &PARSE_LOCK,
        TRACKER_NAME,
        conf().Kinozal.parse_delay(),
        ct,
    )
    .await?;
    let turn = ct
        .run_until_cancelled(PARSER_TURN.lock())
        .await
        .ok_or(trackers::Cancelled)?;
    if let Some(until) = archive_listing_retry_at(&conf().Kinozal) {
        parser_log::write(TRACKER_NAME, format!("Archive paused until {until}"));
        return Err(ArchivePaused.into());
    }
    Ok(turn)
}

/// Build the nested task map: every category × year (current year down to 1990), pages
/// from the year listing pager. Runs in the background.
pub async fn update_tasks_parse() -> String {
    if trackers::is_tracker_disabled(TRACKER_NAME) {
        return trackers::DISABLED_RESULT.into();
    }
    if CLUSTER.is_busy() {
        trackers::log_parse_skipped(TRACKER_NAME, trackers::WORK_RESULT);
        parser_log::write(
            TRACKER_NAME,
            "UpdateTasksParse skipped: sibling job running",
        );
        return trackers::WORK_RESULT.into();
    }

    // Building the map needs a listing, but never spends the hash quota.
    if let Some(until) = archive_listing_retry_at(&conf().Kinozal) {
        trackers::log_parse_skipped(TRACKER_NAME, &format!("source paused until {until}"));
        return trackers::PAUSED_RESULT.into();
    }
    {
        let Ok(_turn) = PARSER_TURN.try_lock() else {
            return trackers::WORK_RESULT.into();
        };
        if let Err(error) = login::ensure_logged_in().await {
            return format!("login failed: {error}");
        }
    }

    let this_year = chrono::Local::now().year();
    let budget = map_time_budget(this_year, &conf().Kinozal);
    trackers::run_in_background(
        TRACKER_NAME,
        "UpdateTasksParse",
        &CLUSTER,
        move |ct| async move {
            let delay_ms = parser::update_tasks_parse_delay_ms(conf().Kinozal.parse_delay());
            let mut pruned = 0;
            'categories: for cat in categories::ids() {
                for year in (FIRST_MAP_YEAR..=this_year).rev() {
                    trackers::check(&ct)?;
                    let turn = match archive_turn(&ct).await {
                        Err(error) if error.is::<ArchivePaused>() => break 'categories,
                        result => result?,
                    };
                    let c = conf();
                    let session = BrowseSession::new(&c.Kinozal);
                    let html = get_browse_html(
                        &session,
                        &format!("{}/browse.php?c={cat}&d={year}&t=1", c.Kinozal.host),
                        &ct,
                    )
                    .await?;
                    drop(turn);
                    trackers::check(&ct)?;
                    if parser::is_login_wall(html.as_deref()) {
                        login::forget_cookie(session.cookie.as_ref());
                        anyhow::bail!("login required during task update");
                    }
                    if delay_ms > 0 {
                        trackers::sleep(delay_ms as u64, &ct).await?;
                    }

                    let arg = format!("&d={year}&t=1");
                    let mismatch =
                        parser::browse_filters_mismatch(html.as_deref(), cat, Some(&arg));
                    if parser::is_stale_listing_html(html.as_deref()) || mismatch {
                        note_stale_browse(&ct).await?;
                    } else if parser::is_valid_browse_page(html.as_deref()) {
                        note_valid_browse();
                    }
                    if mismatch || !parser::is_valid_browse_page(html.as_deref()) {
                        continue;
                    }

                    let page_count = parser::year_task_page_count(html.as_deref().unwrap_or(""));
                    let mut g = TASK_PARSE.lock();
                    let val = g
                        .entry(cat.to_string())
                        .or_default()
                        .entry(arg)
                        .or_default();
                    for page in 0..page_count {
                        if !val.iter().any(|i| i.page == page) {
                            val.push(TaskParse::new(page));
                        }
                    }
                    pruned += parser::prune_pages_beyond_year_count(val, page_count);
                }
            }
            persist_task_parse();
            if pruned > 0 {
                parser_log::write(
                    TRACKER_NAME,
                    format!("UpdateTasksParse pruned {pruned} empty year-tail pages"),
                );
            }
            Ok(())
        },
        Some(budget),
    )
}

fn find_slot<'a>(
    map: &'a mut NestedTaskMap,
    cat: &str,
    arg: &str,
    page: i32,
) -> Option<&'a mut TaskParse> {
    map.get_mut(cat)?
        .get_mut(arg)?
        .iter_mut()
        .find(|x| x.page == page)
}

pub fn parse_all_task() -> String {
    if !trackers::is_tracker_disabled(TRACKER_NAME) {
        if let Some(reason) = quota::blocked(&conf().Kinozal.host, true) {
            trackers::log_parse_skipped(TRACKER_NAME, &reason);
            return reason;
        }
    }
    trackers::run_parse_all_task_in_background(&Starter, &CLUSTER, |ct| async move {
        let cycle_path = cycle::cycle_path_for_tracker(TRACKER_NAME);
        let run = async {
            let (cyc, pending) = {
                let mut g = TASK_PARSE.lock();
                let (cyc, map_count, pending_count) =
                    cycle::begin_nested_full_run(TRACKER_NAME, &mut g);
                parser_log::write(
                    TRACKER_NAME,
                    format!(
                        "ParseAllTask start {}",
                        cycle::format_start_log(&cyc, pending_count, map_count)
                    ),
                );
                let mut pending = Vec::new();
                for (cat, args) in g.iter() {
                    for (arg, pages) in args {
                        for p in pages.iter().filter(|p| cycle::is_pending_in_cycle(p, &cyc)) {
                            pending.push((cat.clone(), arg.clone(), p.page, cycle::retry_order(p)));
                        }
                    }
                }
                pending.sort_by_key(|(_, _, _, order)| *order);
                (cyc, pending)
            };
            let total = pending.len() as i64;
            let mut attempted = 0i64;
            let mut counts = trackers::PageCounts::default();
            trackers::report_progress(TRACKER_NAME, "ParseAllTask", 0, total, None, None);

            for (cat, arg, page, _) in pending {
                trackers::check(&ct)?;
                let res = parse_page(&cat, page, Some(&arg), &ct).await;
                if res.as_ref().is_err_and(|error| error.is::<ArchivePaused>()) {
                    break;
                }
                trackers::check(&ct)?;
                trackers::note_request(TRACKER_NAME);

                let mut g = TASK_PARSE.lock();
                let res = res.inspect_err(|_| {
                    if let Some(slot) = find_slot(&mut g, &cat, &arg, page) {
                        cycle::defer(slot);
                    }
                })?;
                if let Some(slot) = find_slot(&mut g, &cat, &arg, page) {
                    counts.record(cycle::note_attempt(TRACKER_NAME, slot, &cyc, res));
                }
                attempted += 1;
                trackers::report_progress(
                    TRACKER_NAME,
                    "ParseAllTask",
                    attempted,
                    total,
                    Some(&cat),
                    Some(page),
                );
                cycle::persist_after_page_if_needed(
                    &cycle_path,
                    Some(&cyc),
                    TASK_PARSE_PATH,
                    &*g,
                    attempted,
                    total,
                );
                if attempted == total || attempted % trackers::PERSIST_EVERY_PAGES == 0 {
                    parser_log::write(
                        TRACKER_NAME,
                        format!("ParseAllTask {attempted}/{total} pages, {counts}"),
                    );
                }
            }
            anyhow::ensure!(
                counts.failed == 0,
                "{} pages remain incomplete",
                counts.failed
            );
            Ok::<(), anyhow::Error>(())
        };
        let r = run.await;
        persist_task_parse();
        r
    })
}

pub async fn parse_latest(pages: i32) -> String {
    latest_response(pages).await.1
}

async fn latest_response(pages: i32) -> (StatusCode, String) {
    common::run_latest_response(&Starter, &PARSE_LATEST_LOCK, || async move {
        let mut log = String::new();
        let mut counts = trackers::PageCounts::default();
        let ct = trackers::app_stopping();
        let run = async {
            let sw = Instant::now();
            parser_log::write(TRACKER_NAME, format!("Starting ParseLatest pages={pages}"));

            let (cyc, plan) = {
                let mut g = TASK_PARSE.lock();
                let cyc = cycle::load_nested_active_cycle(TRACKER_NAME, &mut g);
                let mut plan: Vec<(String, String, Vec<i32>)> = Vec::new();
                for (cat, args) in g.iter() {
                    for (arg, v) in args {
                        let mut ps: Vec<i32> = v.iter().map(|x| x.page).collect();
                        ps.sort();
                        ps.truncate(pages.max(0) as usize);
                        plan.push((cat.clone(), arg.clone(), ps));
                    }
                }
                (cyc, plan)
            };

            for (cat, arg, ps) in plan {
                for page in ps {
                    let res = parse_page(&cat, page, Some(&arg), &ct).await?;
                    trackers::note_request(TRACKER_NAME);
                    if res {
                        counts.succeeded += 1;
                        if let Some(slot) = find_slot(&mut TASK_PARSE.lock(), &cat, &arg, page) {
                            cycle::mark_done_in_cycle(slot, &cyc);
                        }
                        log.push_str(&format!("{cat} - {arg} - {page}\n"));
                    } else {
                        counts.failed += 1;
                        log.push_str(&format!("{cat} - {arg} - {page} / False\n"));
                    }
                }
            }

            cycle::save_state(&cycle::cycle_path_for_tracker(TRACKER_NAME), &cyc);
            parser_log::write(
                TRACKER_NAME,
                format!("ParseLatest finished: {counts} in {}s", common::took(sw)),
            );
            Ok::<(), anyhow::Error>(())
        };
        let result = run.await;
        persist_task_parse();
        let status = if let Err(e) = result {
            if e.is::<ArchivePaused>() {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    trackers::PAUSED_RESULT.into(),
                );
            }
            parser_log::write(TRACKER_NAME, format!("ParseLatest Error: {e}"));
            log.push_str(&format!("error: {e}\n"));
            StatusCode::SERVICE_UNAVAILABLE
        } else if counts.failed > 0 {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::OK
        };
        (status, log)
    })
    .await
}

pub struct Starter;

#[async_trait::async_trait]
impl trackers::ParseAllStarter for Starter {
    fn tracker_name(&self) -> &'static str {
        TRACKER_NAME
    }

    fn archive_retry_at(&self) -> Option<DateTime<Utc>> {
        let settings = &conf().Kinozal;
        archive_listing_retry_at(settings)
            .max(last_quota(&settings.host).map(|quota| quota.deadline(true)))
    }

    async fn parse_all_task(&self) -> String {
        parse_all_task()
    }
}

pub fn router() -> Router {
    Router::new()
        .route(
            "/cron/kinozal/parse",
            any(|Query(q): Query<HashMap<String, String>>| async move {
                parse_response(q_i32(&q, "page", 0)).await
            }),
        )
        .route(
            "/cron/kinozal/updatetasksparse",
            any(|| async { update_tasks_parse().await }),
        )
        .route(
            "/cron/kinozal/parsealltask",
            any(|| async { parse_all_task() }),
        )
        .route(
            "/cron/kinozal/parselatest",
            any(|Query(q): Query<HashMap<String, String>>| async move {
                latest_response(q_i32(&q, "pages", 5)).await
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_time_budget_includes_the_spacing_for_each_year_and_category() {
        let settings = TrackerSettings::new("", 3);
        let per_year = Duration::from_secs(20 * categories::ids().count() as u64);
        assert_eq!(
            map_time_budget(2026, &settings),
            Duration::from_secs(7200) + per_year * 37,
        );
        assert_eq!(
            map_time_budget(2027, &settings) - map_time_budget(2026, &settings),
            per_year,
        );
    }

    #[test]
    fn only_a_fresh_unfiltered_listing_can_omit_the_query() {
        let host = "https://example.test/";
        assert_eq!(
            browse_url(host, "0", 0, None),
            "https://example.test/browse.php"
        );
        assert_eq!(
            browse_url(host, "0", 0, Some("&d=2020")),
            "https://example.test/browse.php?c=0&page=0&d=2020"
        );
        assert_eq!(
            browse_url(host, "8", 2, None),
            "https://example.test/browse.php?c=8&page=2"
        );
    }

    #[tokio::test]
    async fn cancelling_a_job_stops_waiting_for_another_login() {
        let _held = login::LOGIN_SEMAPHORE.acquire().await.unwrap();
        let ct = CancellationToken::new();
        let mut login = Box::pin(login_for_job(&ct));
        assert!(futures::poll!(&mut login).is_pending());
        ct.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), login)
            .await
            .expect("cancelled jobs should not wait for the login timeout")
            .unwrap_err();
        assert!(error.is::<trackers::Cancelled>());
    }
}
