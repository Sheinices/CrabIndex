// SPDX-License-Identifier: AGPL-3.0-or-later

//! Listing → release page → .torrent jobs. A listing is complete only after its
//! releases have been resolved, including unchanged rows already in FileDB.

mod schedule;
mod status;

pub use status::{last_refusal, Refusal, Stage};

use axum::http::StatusCode;
use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use schedule::Schedule;
use tokio_util::sync::CancellationToken;

use super::{bencode, parser_log};
use crate::config::TrackerSettings;
use crate::models::TorrentDetails;
use crate::net::{
    cf,
    http::{self, DownloadError},
    Req,
};
use crate::{fdb, trackers, util};

/// Avoid repeating a broken download for every episode on the site.
const MAX_CONSECUTIVE_DOWNLOAD_ERRORS: usize = 3;

pub struct Release {
    pub row: TorrentDetails,
    pub download: String,
}

#[derive(Default)]
pub struct Run {
    tracker: &'static str,
    host: String,
    delay_ms: i32,
    previous_refusal: bool,
    schedule: Option<Schedule>,
    pub cancel: CancellationToken,
    fetched: usize,
    added: usize,
    updated: usize,
    skipped: usize,
    pub failed: usize,
    pub empty_pages: usize,
    pub unavailable: bool,
    consecutive_download_errors: usize,
}

impl Run {
    pub fn start(
        tracker: &'static str,
        settings: &TrackerSettings,
        limit_page: i32,
    ) -> Result<Self, (StatusCode, String)> {
        let host = settings.rq_host();
        let previous = last_refusal(tracker, &host);
        let retry = previous.as_ref().and_then(|last| last.retry_at_utc);
        if let Some(until) = retry
            .max(cf::retry_at(&host))
            .filter(|until| *until > Utc::now())
        {
            let reason = format!("paused (source paused until {until})");
            trackers::log_parse_skipped(tracker, &reason);
            return Err((StatusCode::OK, reason));
        }
        Ok(Self {
            tracker,
            schedule: Schedule::load(tracker, &host, limit_page),
            cancel: trackers::app_stopping().child_token(),
            host,
            delay_ms: settings.parse_delay(),
            previous_refusal: previous.is_some(),
            ..Self::default()
        })
    }

    pub fn sections<'a, T>(
        &self,
        categories: &'a [T],
        slug: impl Fn(&T) -> &'static str,
    ) -> &'a [T] {
        let Some(schedule) = &self.schedule else {
            return categories;
        };
        let first = categories
            .iter()
            .position(|cat| schedule.resume_at(slug(cat)).is_some());
        &categories[first.unwrap_or(0)..]
    }

    pub fn page_range(&self, section: &str, limit: i32) -> (i32, i32) {
        self.schedule
            .as_ref()
            .and_then(|s| s.resume_at(section))
            .unwrap_or((1, limit.max(1)))
    }

    pub fn begin_page(&mut self, section: &str, page: i32, last_page: i32) {
        if let Some(schedule) = &mut self.schedule {
            schedule.page(section, page, last_page);
        }
    }

    pub fn resume_posts(&mut self, posts: &mut Vec<String>, last_page: i32) {
        if let Some(schedule) = &mut self.schedule {
            schedule.posts(posts, last_page);
        }
    }

    /// The same rate limit applies to listings, posts and individual files.
    async fn before_request(&mut self) -> bool {
        if self.unavailable {
            return false;
        }
        let wait = trackers::throttle(self.tracker, self.delay_ms, &self.cancel);
        let ready = if let Some(schedule) = &mut self.schedule {
            let result = tokio::time::timeout_at(schedule.deadline, wait).await;
            if result.is_err() || tokio::time::Instant::now() >= schedule.deadline {
                schedule.exhausted = true;
                // Do not count an interrupted listing as a failed source read.
                self.cancel.cancel();
            }
            matches!(result, Ok(Ok(())))
        } else {
            wait.await.is_ok()
        };
        if !ready
            || self.cancel.is_cancelled()
            || trackers::is_tracker_disabled(self.tracker)
            || cf::retry_at(&self.host).is_some()
        {
            self.unavailable = true;
            return false;
        }
        trackers::note_request(self.tracker);
        true
    }

    fn refused(&mut self, stage: Stage, code: u16, retry: Option<DateTime<Utc>>) -> bool {
        if !http::release_refused(code) && retry.is_none() {
            return false;
        }
        let now = Utc::now();
        let retry = retry.or_else(|| (code == 429).then_some(now + TimeDelta::minutes(15)));
        let retry_at_utc = retry
            .filter(|until| *until > now)
            .map(|until| cf::defer_site(&self.host, until));
        parser_log::write(
            self.tracker,
            format!("Source refused stage={stage:?} HTTP {code} retryAt={retry_at_utc:?}"),
        );
        status::save(
            self.tracker,
            &self.host,
            Some(Refusal {
                stage,
                http_status: code,
                at_utc: now,
                retry_at_utc,
            }),
        );
        true
    }

    fn result(&self) -> (StatusCode, &'static str) {
        let any = self.added + self.updated + self.skipped > 0;
        let exhausted = self.schedule.as_ref().is_some_and(|s| s.exhausted);
        if exhausted && self.failed == 0 && self.empty_pages == 0 {
            (StatusCode::OK, trackers::PAUSED_RESULT)
        } else if self.unavailable && !exhausted {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                if any { "partial" } else { "unavailable" },
            )
        } else if !any {
            (StatusCode::BAD_GATEWAY, "empty")
        } else if self.failed > 0 || self.empty_pages > 0 {
            (StatusCode::BAD_GATEWAY, "partial")
        } else {
            (StatusCode::OK, "ok")
        }
    }

    pub fn finish(&self, elapsed: &str) -> (StatusCode, String) {
        let tracker = self.tracker;
        if let Some(schedule) = &self.schedule {
            if schedule.exhausted || !self.unavailable {
                if let Err(error) = schedule.finish() {
                    parser_log::write(tracker, format!("Saving release position failed: {error}"));
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "could not save release position".into(),
                    );
                }
            }
            if schedule.exhausted {
                parser_log::write(
                    tracker,
                    format!("Parse paused after {elapsed}s, position saved"),
                );
            }
        }
        let (status, result) = self.result();
        if status.is_success() && result != trackers::PAUSED_RESULT && self.previous_refusal {
            status::save(tracker, &self.host, None);
        }
        parser_log::write(tracker, format!(
            "Parse finished result={result} (took {elapsed}s) | fetched={}, added={}, updated={}, skipped={}, failed={}, emptyPages={}",
            self.fetched, self.added, self.updated, self.skipped, self.failed, self.empty_pages
        ));
        (status, result.to_owned())
    }

    pub async fn read_listing(&mut self, url: &str, req: &Req) -> Option<String> {
        let body = self.read(Stage::Listing, url, req).await;
        if body.is_none() && !self.cancel.is_cancelled() {
            self.empty_pages += 1;
        }
        body
    }

    async fn read(&mut self, stage: Stage, url: &str, req: &Req) -> Option<String> {
        if !self.before_request().await {
            return None;
        }
        let (body, response) = http::release_page(url, req).await;
        let challenge = response.verification_failed
            || cf::is_challenge(response.status, &response.headers)
            || body.as_deref().is_some_and(cf::is_challenge_body);
        if !challenge && body.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return body;
        }
        let retry = response.header("retry-after");
        let deadline = retry
            .as_deref()
            .and_then(|value| http::retry_deadline(value, Utc::now()));
        self.unavailable = self.refused(stage, response.status, deadline)
            || challenge
            || retry.is_some()
            || cf::retry_at(url).is_some();
        parser_log::write(
            self.tracker,
            format!(
                "Page fetch failed stage={stage:?} status={} challenge={challenge}",
                response.status
            ),
        );
        None
    }

    pub async fn process_post(
        &mut self,
        url: &str,
        req: &Req,
        parse: impl FnOnce(&str) -> Vec<Release>,
    ) {
        let Some(detail) = self.read(Stage::Detail, url, req).await else {
            if !self.cancel.is_cancelled() {
                self.failed += 1;
            }
            return;
        };
        let rows = parse(&detail);
        if rows.is_empty() {
            self.failed += 1;
            let path = url.split('?').next().unwrap_or_default();
            parser_log::write(self.tracker, format!("No releases found on {path}"));
            return;
        }
        let download_req = req.clone().referer(url).timeout(30);
        let before = self.failed;
        self.save(rows, &download_req).await;
        if !self.unavailable && self.failed == before {
            if let Some(schedule) = &mut self.schedule {
                schedule.complete(url);
            }
        }
    }

    async fn save(&mut self, rows: Vec<Release>, req: &Req) {
        let tracker = self.tracker;
        self.fetched += rows.len();
        let mut groups: IndexMap<String, Vec<Release>> = IndexMap::new();
        for release in rows {
            let key = fdb::key_db(&release.row.name, &release.row.originalname);
            groups.entry(key).or_default().push(release);
        }
        for (key, releases) in groups {
            let Some(db) = fdb::open_write(&key) else {
                self.failed += releases.len();
                parser_log::write(tracker, "Could not open FileDB shard");
                continue;
            };
            let mut accepted = Vec::new();
            for release in releases {
                let mut row = release.row;
                let cached = db.with_db(|map| map.get(&row.url).cloned());
                if let Some(old) = &cached {
                    if unchanged(old, &row) {
                        self.skipped += 1;
                        parser_log::write_skipped(tracker, old, Some("no changes"));
                        continue;
                    }
                }
                if row.magnet.is_empty() {
                    if !self.before_request().await {
                        // Other rows may still carry an inline magnet.
                        continue;
                    }
                    if let Err((reason, stop)) =
                        self.resolve(&mut row, &release.download, req).await
                    {
                        parser_log::write_failed(tracker, &row, Some(&reason));
                        self.failed += 1;
                        self.consecutive_download_errors += 1;
                        self.unavailable = stop
                            || self.consecutive_download_errors >= MAX_CONSECUTIVE_DOWNLOAD_ERRORS;
                        if self.unavailable {
                            parser_log::write(
                                tracker,
                                format!(
                                    "Downloads stopped after {} consecutive failures: {reason}",
                                    self.consecutive_download_errors
                                ),
                            );
                        }
                        continue;
                    }
                    self.consecutive_download_errors = 0;
                }
                if db.upsert(&row, None) {
                    accepted.push((row, cached.is_some()));
                } else {
                    self.failed += 1;
                    parser_log::write_failed(tracker, &row, Some("FileDB upsert failed"));
                }
            }
            if !db.flush_changes() {
                self.failed += accepted.len();
                parser_log::write(
                    tracker,
                    format!("FileDB did not persist {} rows", accepted.len()),
                );
                continue;
            }
            for (row, updated) in accepted {
                if updated {
                    self.updated += 1;
                    parser_log::write_updated(tracker, &row, Some("magnet/title updated"));
                } else {
                    self.added += 1;
                    parser_log::write_added(tracker, &row);
                }
            }
        }
    }

    async fn resolve(
        &mut self,
        row: &mut TorrentDetails,
        url: &str,
        req: &Req,
    ) -> Result<(), (String, bool)> {
        let bytes = http::download_with_status(url, req)
            .await
            .map_err(|status| match status {
                DownloadError::InvalidBody => ("empty or truncated torrent".to_owned(), false),
                DownloadError::Status { code, retry_at } => {
                    let stop = self.refused(Stage::Download, code, retry_at);
                    (format!("torrent HTTP {code}"), stop)
                }
                DownloadError::Request => ("torrent request failed".to_owned(), false),
            })?;
        let magnet = if req.cookie.is_some() {
            bencode::magnet_no_trackers(&bytes)
        } else {
            bencode::magnet(&bytes)
        };
        if let Some(magnet) = magnet {
            row.magnet = magnet;
            if row.sizeName.trim().is_empty() {
                row.sizeName = bencode::size_name(&bytes).unwrap_or_default();
            }
            return Ok(());
        }
        let text = String::from_utf8_lossy(&bytes);
        if text.trim_start().starts_with("magnet:?") {
            if let Some(magnet) = util::embedded_magnet(&text) {
                row.magnet = magnet;
                return Ok(());
            }
        }
        if cf::is_challenge_body(&text) {
            return Err(("challenge instead of torrent".to_owned(), true));
        }
        Err((format!("invalid torrent ({} bytes)", bytes.len()), false))
    }
}

fn unchanged(old: &TorrentDetails, row: &TorrentDetails) -> bool {
    let Some(hash) = util::magnet_infohash(&old.magnet) else {
        return false;
    };
    old.title.trim() == row.title.trim()
        && (row.magnet.is_empty() || util::magnet_infohash(&row.magnet) == Some(hash))
}
