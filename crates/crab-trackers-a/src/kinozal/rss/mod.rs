// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Discover IDs independently of authenticated pages. Checkpoint before login
//! and acknowledge a job only after FileDB has committed the matching release.

mod feed;
mod queue;

pub use feed::endpoint;

use anyhow::{ensure, Context};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use crab_core::config::TrackerSettings;
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, login_status, parse_status::ListingAttempt};
use crab_core::{conf, fdb};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{
    fetch_hash, listing_blocked, login, login_for_job, parser, quota, source, HashError, HashStats,
    TRACKER_NAME,
};
use queue::Queue;

// Leave room in the standard 900 second job for RSS, throttling and disk I/O.
const HASH_BUDGET: Duration = Duration::from_secs(12 * 60);

pub(super) fn archive_retry_at(settings: &TrackerSettings) -> Option<DateTime<Utc>> {
    queue::archive_retry_at(&Url::parse(&settings.host).ok()?)
}

// Only aggregate results belong in the checkpoint and the admin response.
// Detailed errors can contain release IDs or site-specific information.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum HashOutcome {
    Saved,
    Missing,
    RateLimited,
    DailyLimit,
    Failed,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HashRun {
    at_utc: DateTime<Utc>,
    attempted: usize,
    saved: usize,
    outcome: HashOutcome,
    last_success_utc: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HashQueueStatus {
    pub source: &'static str,
    pub pending: usize,
    pub retry_at_utc: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_run: Option<HashRun>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    consecutive_429: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    daily_limit: Option<u32>,
}

/// Report the last durable checkpoint. Reading it never reserves a browser
/// request, starts a login or exposes release IDs, titles or the feed URL.
pub fn hash_queue_status(settings: &TrackerSettings) -> anyhow::Result<Option<HashQueueStatus>> {
    let source = if endpoint(settings)?.is_some() {
        "rss"
    } else {
        "html"
    };
    let queue = Queue::load(&queue::path(&Url::parse(&settings.host)?))?;
    let pause = source::active_http_pause(&settings.host);
    let now = Utc::now();
    let quota = quota::last_quota(&settings.host).filter(|q| q.deadline(false) > now);
    if queue.pending.is_empty() && queue.last_run.is_none() && pause.is_none() && quota.is_none() {
        return Ok(None);
    }
    let retry_at_utc = queue
        .next_try()
        .max(queue.next_turn())
        .max(super::listing_retry_at(settings))
        .max(quota.as_ref().map(|q| q.deadline(false)))
        .filter(|until| *until > now);
    Ok(Some(HashQueueStatus {
        source,
        pending: queue.pending.len(),
        retry_at_utc,
        last_run: queue.last_run,
        http_status: pause.as_ref().and_then(|p| p.status),
        consecutive_429: pause.map(|p| p.consecutive_429).filter(|&n| n > 0),
        daily_limit: quota.map(|q| q.limit),
    }))
}

fn check_settings(settings: &TrackerSettings) -> anyhow::Result<()> {
    login::check_settings(settings).map_err(anyhow::Error::msg)?;
    ensure!(
        conf().Kinozal.feedUrl == settings.feedUrl && !trackers::is_tracker_disabled(TRACKER_NAME),
        "Kinozal settings changed during request"
    );
    Ok(())
}

#[derive(Default)]
struct Progress {
    attempted: usize,
    saved: usize,
    saved_new: usize,
    last_saved_utc: Option<DateTime<Utc>>,
    stats: HashStats,
    may_login: bool,
}

impl Progress {
    fn used(&self) -> usize {
        self.attempted + self.stats.cached
    }

    fn append_summary(&self, summary: &mut String, remaining: usize) {
        summary.push_str(&format!(
            " attempted={} saved={} cached={} missingHash={} remaining={remaining} new={}",
            self.attempted, self.saved, self.stats.cached, self.stats.missing, self.saved_new
        ));
    }

    fn report(&self, host: &str, failed: bool, previous: Option<&HashRun>) -> HashRun {
        let outcome = if failed {
            if source::active_http_pause(host).is_some_and(|p| p.status == Some(429)) {
                HashOutcome::RateLimited
            } else if quota::blocked(host, false).is_some() {
                HashOutcome::DailyLimit
            } else {
                HashOutcome::Failed
            }
        } else if self.stats.missing > 0 {
            HashOutcome::Missing
        } else {
            HashOutcome::Saved
        };
        HashRun {
            at_utc: Utc::now(),
            attempted: self.attempted,
            saved: self.saved,
            outcome,
            last_success_utc: self
                .last_saved_utc
                .or_else(|| previous.and_then(|run| run.last_success_utc)),
        }
    }
}

fn auth_source(settings: &TrackerSettings) -> &'static str {
    if settings.cookie_opt().is_some() {
        "cookie"
    } else if login::cookie_header(settings).is_some() {
        "session"
    } else if settings.login_u().trim().is_empty() || settings.login_p().trim().is_empty() {
        "missing"
    } else {
        "password"
    }
}

fn hash_blocked(settings: &TrackerSettings) -> Option<String> {
    listing_blocked(settings).or_else(|| {
        quota::blocked(&settings.host, false).map(|reason| format!("paused ({reason})"))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HashPhase {
    BeforeListing,
    AfterListing,
}

async fn resolve(
    settings: &TrackerSettings,
    queue: &mut Queue,
    progress: &mut Progress,
    phase: HashPhase,
    ct: &CancellationToken,
) -> anyhow::Result<()> {
    let limit = queue.request_limit();
    let mut jobs = queue.due(Utc::now(), progress.used());
    if phase == HashPhase::BeforeListing {
        jobs.truncate(1);
    }
    for id in jobs {
        if progress.attempted >= limit {
            break;
        }
        trackers::check(ct)?;
        check_settings(settings)?;
        let job = &mut queue.pending[&id];
        let mut row = job
            .row(&settings.host, id)
            .context("invalid queued release")?;
        if job.current(id, &row) {
            // Another listing may have completed the job since the previous run.
            queue.pending.shift_remove(&id);
            progress.stats.cached += 1;
            continue;
        }
        if login::cookie_header(settings).is_none() {
            ensure!(progress.may_login, "id={id} login required");
            progress.may_login = false;
            login_for_job(ct).await?;
            check_settings(settings)?;
        }

        progress.attempted += 1;
        let result = loop {
            let result = fetch_hash(settings, id, job.listing_category(), 0, None, ct).await;
            trackers::check(ct)?;
            check_settings(settings)?;
            if !progress.may_login || !matches!(result, Err(HashError::SessionExpired)) {
                break result;
            }
            progress.may_login = false;
            login_for_job(ct).await?;
            check_settings(settings)?;
        };
        match result {
            Ok(hash) => {
                progress.stats.repeated = None;
                row.magnet = format!("magnet:?xt=urn:btih:{}", hash.to_ascii_uppercase());
                ensure!(job.save(row), "FileDB write failed for id={id}");
                progress.saved_new += usize::from(!job.revision);
                queue.pending.shift_remove(&id);
                progress.saved += 1;
                progress.last_saved_utc = Some(Utc::now());
                if login_status::get(TRACKER_NAME).is_none_or(|s| !s.ok) {
                    login_status::report(TRACKER_NAME, Ok(()));
                }
            }
            Err(HashError::Missing {
                reason,
                fingerprint,
            }) => {
                job.defer(Utc::now());
                progress.stats.missing_hash(id, reason, fingerprint);
                if let Some(reason) = progress.stats.pause.take() {
                    anyhow::bail!(reason);
                }
            }
            Err(HashError::SessionExpired) => {
                anyhow::bail!("id={id} login required");
            }
            Err(HashError::Unavailable(reason)) => {
                anyhow::bail!("id={id} details unavailable: {reason}");
            }
        }
    }
    Ok(())
}

/// Page zero shares one queue and one hash budget across recovery, RSS and
/// HTML. Returning None hands that same queue to the HTML listing.
pub(super) async fn start_fresh(
    settings: &TrackerSettings,
    fresh: &mut FreshQueue,
    ct: &CancellationToken,
) -> Option<(StatusCode, String)> {
    let (status, message) = match run(settings, fresh, ct).await {
        Ok(result) => result?,
        Err(error) => {
            let mut message = format!("fresh parse error: {error:#}");
            if fresh.progress.used() > 0 {
                fresh
                    .progress
                    .append_summary(&mut message, fresh.queue.pending.len());
            }
            (StatusCode::SERVICE_UNAVAILABLE, message)
        }
    };
    parser_log::write(TRACKER_NAME, &message);
    Some((status, message))
}

async fn run(
    settings: &TrackerSettings,
    fresh: &mut FreshQueue,
    ct: &CancellationToken,
) -> anyhow::Result<Option<(StatusCode, String)>> {
    let feed = endpoint(settings)?;
    if let Some(response) = fresh.paced_turn(settings, ct).await? {
        return Ok(Some(response));
    }
    if let Some(response) = fresh.recover(settings, ct).await? {
        return Ok(Some(response));
    }
    let Some(feed) = feed else {
        return Ok(None);
    };
    let queue = &mut fresh.queue;
    let attempt = ListingAttempt::new(TRACKER_NAME, Some(ct));
    let response = ct
        .run_until_cancelled(feed::fetch(settings, &feed, ct))
        .await
        .ok_or(trackers::Cancelled)??;
    check_settings(settings)?;
    let now = Utc::now();
    let (listing, issue) = match response {
        feed::Response::Ready(listing) => (listing, None),
        feed::Response::Missing if queue.next_try().is_none_or(|when| when > now) => {
            parser_log::write(TRACKER_NAME, "RSS unavailable, using HTML");
            return Ok(None);
        }
        feed::Response::Missing => (feed::Listing::default(), Some("feed missing".into())),
        feed::Response::Invalid(reason) => (feed::Listing::default(), Some(reason)),
    };

    let count = listing.releases.len();
    let before = queue.pending.len();
    let added = queue.add(listing.releases, &settings.host, now);
    let invalid = listing.invalid + added.invalid;
    let pending = queue.pending.len();
    let complete = issue.is_none() && invalid == 0;
    let recorded = complete && queue.record_listing(now);
    if added.queued > 0 || before != pending || recorded {
        queue.save(&fresh.path)?;
    }
    attempt.finish(complete);
    let status = if added.overflow > 0 {
        StatusCode::SERVICE_UNAVAILABLE
    } else if complete {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };

    let auth = auth_source(settings);
    let mut summary = format!(
        "RSS items={count} skipped={} invalid={invalid} known={} queued={} overflow={} pending={pending} auth={auth}",
        listing.skipped, added.known, added.queued, added.overflow
    );
    if let Some(reason) = issue {
        summary.push_str(&format!(" / {reason}"));
    }
    if let Some(reason) = hash_blocked(settings) {
        return Ok(Some((status, format!("{reason} {summary}"))));
    }

    // Log the committed backlog immediately, before a potentially slow login.
    if pending > 0 {
        parser_log::write(
            TRACKER_NAME,
            format!("RSS checkpoint pending={pending} auth={auth}"),
        );
    }
    let (status, summary) = fresh
        .process(settings, ct, HashPhase::AfterListing, status, summary)
        .await?;
    if status.is_success() {
        source::fresh_finished(&settings.host);
    }
    Ok(Some((status, summary)))
}

/// A single checkpoint per site, including when an RSS read falls back to HTML.
pub(super) struct FreshQueue {
    path: String,
    queue: Queue,
    html_overflow: usize,
    progress: Progress,
    remaining: Duration,
}

impl FreshQueue {
    pub fn load(settings: &TrackerSettings) -> anyhow::Result<Self> {
        let path = queue::path(&Url::parse(&settings.host)?);
        let queue = Queue::load(&path)?;
        Ok(Self {
            path,
            queue,
            html_overflow: 0,
            progress: Progress {
                // At most one password login across both phases. Never
                // replace a configured cookie.
                may_login: settings.cookie_opt().is_none(),
                ..Progress::default()
            },
            remaining: HASH_BUDGET,
        })
    }

    pub fn needs_mixed_listing(&self) -> bool {
        self.queue.paced_until().is_some()
            || self.progress.used() > 0
            || self.queue.next_try().is_some_and(|when| when <= Utc::now())
    }

    /// Reserve the smaller budget even on turns that will read a listing.
    /// Queue-only runs do not count as successful or failed listing reads.
    async fn paced_turn(
        &mut self,
        settings: &TrackerSettings,
        ct: &CancellationToken,
    ) -> anyhow::Result<Option<(StatusCode, String)>> {
        let now = Utc::now();
        if let Some(until) = self.queue.start_turn(&settings.host, now) {
            return Ok(Some((
                StatusCode::OK,
                format!("paused (next paced turn at {until})"),
            )));
        }
        if self.queue.paced_until().is_none() {
            return Ok(None);
        }

        trackers::check(ct)?;
        check_settings(settings)?;
        self.queue.save(&self.path)?;
        if self.queue.listing_first_after_429
            || source::needs_fresh(&settings.host)
            || !self.queue.reuse_listing(now)
        {
            return Ok(None);
        }
        if let Some(reason) = hash_blocked(settings) {
            return Ok(Some((StatusCode::OK, reason)));
        }

        let message = format!("Paced hash queue pending={}", self.queue.pending.len());
        self.process(
            settings,
            ct,
            HashPhase::AfterListing,
            StatusCode::OK,
            message,
        )
        .await
        .map(Some)
    }

    async fn recover(
        &mut self,
        settings: &TrackerSettings,
        ct: &CancellationToken,
    ) -> anyhow::Result<Option<(StatusCode, String)>> {
        let host = &settings.host;
        let Some((429, until)) = source::last_http_refusal(host) else {
            return Ok(None);
        };
        let now = Utc::now();
        if until > now
            || self.queue.next_try().is_none_or(|when| when > now)
            || hash_blocked(settings).is_some()
            || auth_source(settings) == "missing"
        {
            return Ok(None);
        }

        trackers::check(ct)?;
        check_settings(settings)?;
        // Record the next turn before either network operation. A refusal
        // on the listing can otherwise exit without saving any queue data.
        let hash_first = !self.queue.listing_first_after_429;
        self.queue.listing_first_after_429 = hash_first;
        self.queue.save(&self.path)?;
        let first = if hash_first { "hash" } else { "listing" };
        let message = format!(
            "429 recovery first={first} pending={}",
            self.queue.pending.len()
        );
        parser_log::write(TRACKER_NAME, &message);
        if !hash_first {
            return Ok(None);
        }

        let (status, summary) = self
            .process(
                settings,
                ct,
                HashPhase::BeforeListing,
                StatusCode::OK,
                message,
            )
            .await?;
        if status == StatusCode::SERVICE_UNAVAILABLE {
            return Ok(Some((status, summary)));
        }
        // The first job is durable even if reading the listing fails.
        // An individual missing file does not prevent discovering new IDs.
        parser_log::write(TRACKER_NAME, &summary);
        Ok(None)
    }

    pub fn checkpoint(
        &mut self,
        settings: &TrackerSettings,
        jobs: impl ExactSizeIterator<Item = (i32, parser::ListingRow, bool)>,
        mixed: bool,
    ) -> anyhow::Result<usize> {
        check_settings(settings)?;
        let now = Utc::now();
        let count = jobs.len();
        let mut accepted = 0;
        let mut error = None;
        for (id, row, known) in jobs {
            match self.queue.add_html(id, row, mixed, known, now) {
                Ok(queued) => accepted += usize::from(queued),
                Err(err) => error = Some(err),
            }
        }
        let recorded = error.is_none() && mixed && self.queue.record_listing(now);
        // Keep the accepted jobs even when the queue filled up mid-page.
        if accepted > 0 || recorded {
            self.queue.save(&self.path)?;
        }
        if let Some(error) = error {
            return Err(error);
        }
        self.html_overflow += count - accepted;
        Ok(accepted)
    }

    pub async fn finish_html(
        &mut self,
        settings: &TrackerSettings,
        ct: &CancellationToken,
        start: Instant,
    ) -> anyhow::Result<(StatusCode, String)> {
        let pending = self.queue.pending.len();
        if pending == 0 && !self.queue.listing_first_after_429 {
            return Ok((StatusCode::OK, String::new()));
        }
        let mut message = format!("HTML hash queue pending={pending}");
        let status = if self.html_overflow > 0 {
            message.push_str(&format!(" overflow={}", self.html_overflow));
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        parser_log::write(TRACKER_NAME, &message);
        if let Some(reason) =
            listing_blocked(settings).or_else(|| quota::blocked(&settings.host, false))
        {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                format!("{message} / {reason}"),
            ));
        }
        // A regular HTML turn can already have spent much of the cron
        // timeout reading sections. Leave a minute for flushing and exit.
        let remaining = Duration::from_secs(14 * 60).saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok((
                StatusCode::OK,
                format!("paused ({message}, time budget exhausted)"),
            ));
        }
        self.remaining = self.remaining.min(remaining);
        let (status, summary) = self
            .process(settings, ct, HashPhase::AfterListing, status, message)
            .await?;
        parser_log::write(TRACKER_NAME, &summary);
        if status.is_success() && self.queue.pending.is_empty() {
            return Ok((status, String::new()));
        }
        Ok((status, summary))
    }

    async fn process(
        &mut self,
        settings: &TrackerSettings,
        ct: &CancellationToken,
        phase: HashPhase,
        mut status: StatusCode,
        mut summary: String,
    ) -> anyhow::Result<(StatusCode, String)> {
        let queue = &mut self.queue;
        let progress = &mut self.progress;
        let attempted_before = progress.attempted;
        let completed_before = progress.saved + progress.stats.cached;
        let start = Instant::now();
        let work = resolve(settings, queue, progress, phase, ct);
        let result = tokio::time::timeout(self.remaining, work)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("hash time budget exhausted")));
        self.remaining = self.remaining.saturating_sub(start.elapsed());

        // Commit partial progress even if a later request was refused or cancelled.
        let stats = &progress.stats;
        let completed = progress.saved + stats.cached > completed_before;
        if completed {
            // The master index can contain hundreds of thousands of keys.
            tokio::task::spawn_blocking(fdb::try_save_changes_if_dirty)
                .await?
                .context("could not save FileDB index")?;
        }
        // Keep the last actual attempt across empty RSS reads and paused runs.
        // In particular a 429 changes no jobs, but is useful even after restart.
        let report = (progress.attempted > attempted_before || result.is_err())
            && !ct.is_cancelled()
            && check_settings(settings).is_ok();
        if report {
            queue.last_run =
                Some(progress.report(&settings.host, result.is_err(), queue.last_run.as_ref()));
        }
        let recovered =
            phase == HashPhase::AfterListing && queue.listing_first_after_429 && result.is_ok();
        if recovered {
            queue.listing_first_after_429 = false;
        }
        if report || recovered || completed || stats.missing > 0 {
            queue.save(&self.path)?;
        }
        progress.append_summary(&mut summary, queue.pending.len());
        if let Some(until) = queue.paced_until() {
            summary.push_str(&format!(
                " pacedUntil={} budget={}",
                until.to_rfc3339(),
                queue.request_limit()
            ));
        }
        if let Err(error) = result {
            status = StatusCode::SERVICE_UNAVAILABLE;
            summary.push_str(&format!(" / {error}"));
        } else if let Some(reason) = &stats.first_error {
            if status.is_success() {
                status = StatusCode::BAD_GATEWAY;
            }
            summary.push_str(&format!(" / {reason}"));
        }
        Ok((status, summary))
    }
}
