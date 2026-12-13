// SPDX-License-Identifier: AGPL-3.0-or-later

//! Listing → release page → .torrent jobs. A listing is complete only after its
//! releases have been resolved, including unchanged rows already in FileDB.

use axum::http::StatusCode;
use indexmap::IndexMap;

use super::{bencode, parser_log};
use crate::models::TorrentDetails;
use crate::net::{
    cf,
    http::{self, DownloadError},
    Req,
};
use crate::{fdb, util};

/// Avoid repeating a broken download for every episode on the site.
const MAX_CONSECUTIVE_DOWNLOAD_ERRORS: usize = 3;

pub struct Release {
    pub row: TorrentDetails,
    pub download: String,
}

#[derive(Default)]
pub struct Run {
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
    fn result(&self) -> (StatusCode, &'static str) {
        let any = self.added + self.updated + self.skipped > 0;
        if self.unavailable {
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

    pub fn finish(&self, tracker: &str, elapsed: &str) -> (StatusCode, String) {
        let (status, result) = self.result();
        parser_log::write(tracker, format!(
            "Parse finished result={result} (took {elapsed}s) | fetched={}, added={}, updated={}, skipped={}, failed={}, emptyPages={}",
            self.fetched, self.added, self.updated, self.skipped, self.failed, self.empty_pages
        ));
        (status, result.to_owned())
    }

    /// Keep a refusal from causing another request for every release on the site.
    pub async fn read(&mut self, tracker: &str, url: &str, req: &Req) -> Option<String> {
        let (body, response) = http::base_get(url, req).await;
        let challenge = body.as_deref().is_some_and(cf::is_challenge_body);
        if !challenge && body.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return body;
        }
        self.unavailable = challenge
            || stop_on_status(response.status)
            || response.header("retry-after").is_some()
            || cf::retry_at(url).is_some();
        let path = url.split('?').next().unwrap_or_default();
        parser_log::write(
            tracker,
            format!(
                "Page fetch failed path={path} status={} challenge={challenge}",
                response.status
            ),
        );
        None
    }

    pub async fn process_post(
        &mut self,
        tracker: &str,
        url: &str,
        req: &Req,
        parse: impl FnOnce(&str) -> Vec<Release>,
    ) {
        let Some(detail) = self.read(tracker, url, req).await else {
            self.failed += 1;
            return;
        };
        let rows = parse(&detail);
        if rows.is_empty() {
            self.failed += 1;
            let path = url.split('?').next().unwrap_or_default();
            parser_log::write(tracker, format!("No releases found on {path}"));
            return;
        }
        let download_req = req.clone().referer(url).timeout(30);
        self.save(tracker, rows, &download_req).await;
    }

    async fn save(&mut self, tracker: &str, rows: Vec<Release>, req: &Req) {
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
                    if self.unavailable {
                        // Other rows may still carry an inline magnet.
                        continue;
                    }
                    if let Err((reason, stop)) = resolve(&mut row, &release.download, req).await {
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
}

fn unchanged(old: &TorrentDetails, row: &TorrentDetails) -> bool {
    let Some(hash) = util::magnet_infohash(&old.magnet) else {
        return false;
    };
    old.title.trim() == row.title.trim()
        && (row.magnet.is_empty() || util::magnet_infohash(&row.magnet) == Some(hash))
}

fn stop_on_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 429 | 503)
}

async fn resolve(row: &mut TorrentDetails, url: &str, req: &Req) -> Result<(), (String, bool)> {
    let bytes = http::download_with_status(url, req)
        .await
        .map_err(|status| match status {
            DownloadError::InvalidBody => ("empty or truncated torrent".to_owned(), false),
            DownloadError::Status(code) => (format!("torrent HTTP {code}"), stop_on_status(code)),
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
