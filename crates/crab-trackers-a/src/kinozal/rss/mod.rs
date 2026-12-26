// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Discover IDs independently of authenticated pages. Checkpoint before login
//! and acknowledge a job only after FileDB has committed the matching release.

mod feed;
mod queue;

pub use feed::endpoint;

use anyhow::{ensure, Context};
use axum::http::StatusCode;
use chrono::Utc;
use crab_core::config::TrackerSettings;
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, login_status, parse_status::ListingAttempt};
use crab_core::{conf, fdb};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use super::{
    fetch_hash, listing_blocked, login, login_for_job, quota, HashError, HashStats, TRACKER_NAME,
};
use queue::Queue;

// Leave room in the standard 900 second job for RSS, throttling and disk I/O.
const HASH_BUDGET: Duration = Duration::from_secs(12 * 60);

fn check_settings(settings: &TrackerSettings) -> anyhow::Result<()> {
    login::check_settings(settings).map_err(anyhow::Error::msg)?;
    ensure!(
        conf().Kinozal.feedUrl == settings.feedUrl && !trackers::is_tracker_disabled(TRACKER_NAME),
        "Kinozal RSS settings changed during request"
    );
    Ok(())
}

#[derive(Default)]
struct Progress {
    saved: usize,
    stats: HashStats,
}

async fn resolve(
    settings: &TrackerSettings,
    queue: &mut Queue,
    progress: &mut Progress,
    ct: &CancellationToken,
) -> anyhow::Result<()> {
    let mut logged_in = false;
    for id in queue.due(Utc::now()) {
        trackers::check(ct)?;
        check_settings(settings)?;
        let job = &mut queue.pending[&id];
        let mut row = job
            .release
            .row(&settings.host, id)
            .context("invalid queued release")?;
        if queue::lookup(id, &job.release, &row) == queue::Cached::Current {
            // Another listing may have completed the job since the previous run.
            queue.pending.shift_remove(&id);
            progress.stats.cached += 1;
            continue;
        }
        if !logged_in {
            login_for_job(ct).await?;
            logged_in = true;
        }

        let result = fetch_hash(settings, id, &job.release.category, 0, None, ct).await;
        trackers::check(ct)?;
        check_settings(settings)?;
        match result {
            Ok(hash) => {
                progress.stats.repeated = None;
                row.magnet = format!("magnet:?xt=urn:btih:{}", hash.to_ascii_uppercase());
                ensure!(
                    fdb::upsert_partial(row, queue::merge),
                    "FileDB write failed for id={id}"
                );
                queue.pending.shift_remove(&id);
                progress.saved += 1;
                if login_status::get(TRACKER_NAME).is_some_and(|s| !s.ok) {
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
            Err(HashError::Unavailable(reason)) => {
                anyhow::bail!("id={id} details unavailable: {reason}");
            }
        }
    }
    Ok(())
}

pub(super) async fn parse(
    settings: &TrackerSettings,
    ct: &CancellationToken,
) -> Option<(StatusCode, String)> {
    let (status, message) = match run(settings, ct).await {
        Ok(result) => result?,
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("RSS error: {error:#}"),
        ),
    };
    parser_log::write(TRACKER_NAME, &message);
    Some((status, message))
}

async fn run(
    settings: &TrackerSettings,
    ct: &CancellationToken,
) -> anyhow::Result<Option<(StatusCode, String)>> {
    let Some(feed) = endpoint(settings)? else {
        return Ok(None);
    };
    let path = queue::path(&feed);
    let mut queue = Queue::load(&path)?;
    let attempt = ListingAttempt::new(TRACKER_NAME, Some(ct));
    let response = ct
        .run_until_cancelled(feed::fetch(settings, &feed, ct))
        .await
        .ok_or(trackers::Cancelled)??;
    check_settings(settings)?;
    let now = Utc::now();
    let (listing, issue) = match response {
        feed::Response::Ready(listing) => (listing, None),
        feed::Response::Missing if queue.due(now).is_empty() => {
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
    if added.queued > 0 || before != pending {
        queue.save(&path)?;
    }
    let complete = issue.is_none() && invalid == 0;
    attempt.finish(complete);
    let mut status = if added.overflow > 0 {
        StatusCode::SERVICE_UNAVAILABLE
    } else if complete {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };

    let mut summary = format!(
        "RSS items={count} skipped={} invalid={invalid} known={} queued={} overflow={} pending={pending}",
        listing.skipped, added.known, added.queued, added.overflow
    );
    if let Some(reason) = issue {
        summary.push_str(&format!(" / {reason}"));
    }
    let blocked = listing_blocked(settings).or_else(|| {
        quota::blocked(&settings.host, false).map(|reason| format!("paused ({reason})"))
    });
    if let Some(reason) = blocked {
        return Ok(Some((status, format!("{reason} {summary}"))));
    }

    // Log the committed backlog immediately, before a potentially slow login.
    if pending > 0 {
        parser_log::write(TRACKER_NAME, format!("RSS checkpoint pending={pending}"));
    }
    let mut progress = Progress::default();
    let result = tokio::time::timeout(
        HASH_BUDGET,
        resolve(settings, &mut queue, &mut progress, ct),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("hash time budget exhausted")));

    // Commit partial progress even if a later request was refused or cancelled.
    let stats = progress.stats;
    if progress.saved + stats.cached > 0 {
        // The master index can contain hundreds of thousands of keys.
        tokio::task::spawn_blocking(fdb::try_save_changes_if_dirty)
            .await?
            .context("could not save FileDB index")?;
    }
    if progress.saved + stats.cached + stats.missing > 0 {
        queue.save(&path)?;
    }
    summary.push_str(&format!(
        " saved={} cached={} missingHash={} remaining={}",
        progress.saved,
        stats.cached,
        stats.missing,
        queue.pending.len()
    ));
    if let Err(error) = result {
        status = StatusCode::SERVICE_UNAVAILABLE;
        summary.push_str(&format!(" / {error}"));
    } else if let Some(reason) = stats.first_error {
        if status.is_success() {
            status = StatusCode::BAD_GATEWAY;
        }
        summary.push_str(&format!(" / {reason}"));
    }
    Ok(Some((status, summary)))
}
