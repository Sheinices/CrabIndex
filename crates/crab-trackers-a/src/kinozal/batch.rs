// SPDX-License-Identifier: AGPL-3.0-or-later

//! Save inline and cached magnets as soon as a listing arrives. Spend the
//! limited detail requests across all categories, before revisiting old IDs.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::future::ready;

use crab_core::config::TrackerSettings;
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_core::parsing::parser_log;
use crab_core::trackers;
use tokio_util::sync::CancellationToken;

use super::{
    archive_turn, fetch_hash, parser, rss::FreshQueue, HashError, HashStats, ALL_CATEGORIES,
    TRACKER_NAME,
};

struct Pending {
    page: usize,
    id: i32,
    known: bool,
    item: parser::ListingRow,
}

struct Page {
    cat: String,
    parsed: usize,
    saved: usize,
    queued: usize,
    stats: HashStats,
}

#[derive(Default)]
pub(super) struct Batch {
    pages: Vec<Page>,
    pending: Vec<Pending>,
}

impl Batch {
    pub async fn add(&mut self, cat: &str, rows: Vec<parser::ListingRow>, ct: &CancellationToken) {
        let page = self.pages.len();
        let parsed = rows.len();
        let mut stats = HashStats::default();
        let saved = fdb::upsert_counted(rows, fdb::by_url_or_id, |mut item, cached| {
            if ct.is_cancelled() {
                return ready(None);
            }
            let row = &mut item.row;
            if !row.magnet.is_empty() {
                return ready(Some(item));
            }
            let Some(id) = parser::try_get_details_id(&row.url) else {
                return ready(None);
            };
            // Older imports may be stored under a different name. The global
            // index is a hint, never a substitute for checking the revision.
            let cached = cached.or_else(|| {
                let key = fdb::id_index::lookup(TRACKER_NAME, id)?;
                let shard = fdb::open_read(&key, false, false);
                fdb::by_url_or_id(&shard, row)
            });
            if let Some(old) = &cached {
                if parser::should_skip_hash_fetch(old, row) {
                    row.magnet.clone_from(&old.magnet);
                    stats.cached += 1;
                    return ready(Some(item));
                }
            }
            self.pending.push(Pending {
                page,
                id,
                known: cached.is_some(),
                item,
            });
            ready(None)
        })
        .await;
        self.pages.push(Page {
            cat: cat.to_owned(),
            parsed,
            saved,
            queued: 0,
            stats,
        });
    }

    /// Only page zero has a persistent queue. A listing is accepted after
    /// both its immediate saves and its outstanding jobs are on disk.
    pub fn checkpoint(
        &mut self,
        settings: &TrackerSettings,
        fresh: &mut FreshQueue,
    ) -> anyhow::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let page = &mut self.pages[self.pending[0].page];
        let count = self.pending.len();
        let jobs = self
            .pending
            .drain(..)
            .map(|job| (job.id, job.item, job.known));
        fresh.checkpoint(settings, jobs, page.cat == ALL_CATEGORIES)?;
        page.queued = count;
        Ok(())
    }

    pub async fn resolve(
        &mut self,
        page: i32,
        arg: Option<&str>,
        ct: &CancellationToken,
    ) -> anyhow::Result<()> {
        let archive = arg.is_some();
        let config = crab_core::conf();
        if !archive {
            self.pending
                .sort_by_key(|job| (job.known, Reverse(job.item.row.createTime), Reverse(job.id)));
            let new = self.pending.iter().filter(|item| !item.known).count();
            parser_log::write(
                TRACKER_NAME,
                format!(
                    "Hash queue categories={} new={new} revisions={}",
                    self.pages.len(),
                    self.pending.len() - new
                ),
            );
        }
        let mut resolved = HashMap::<i32, TorrentDetails>::new();
        let mut new_saved = 0;
        let mut pause = None;
        for job in self.pending.drain(..) {
            trackers::check(ct)?;
            let current = &mut self.pages[job.page];
            let id = job.id;
            if let Some(stored) = resolved.get(&id) {
                if parser::should_skip_hash_fetch(stored, &job.item.row) {
                    current.saved += 1;
                    current.stats.cached += 1;
                } else {
                    current
                        .stats
                        .missing_hash(id, "conflicting revision".into(), None);
                }
                continue;
            }
            let result = {
                let _turn = if archive {
                    Some(archive_turn(ct).await?)
                } else {
                    None
                };
                fetch_hash(&config.Kinozal, id, &current.cat, page, arg, ct).await
            };
            match result {
                Ok(hash) => {
                    current.stats.repeated = None;
                    let mut row = job.item.row;
                    row.magnet = format!("magnet:?xt=urn:btih:{}", hash.to_ascii_uppercase());
                    let saved =
                        fdb::upsert_counted(vec![row.clone()], fdb::by_url, |t, _| ready(Some(t)))
                            .await;
                    if saved == 1 {
                        current.saved += 1;
                        new_saved += usize::from(!job.known);
                        resolved.insert(id, row);
                    }
                }
                Err(HashError::Missing {
                    reason,
                    fingerprint,
                }) => {
                    current.stats.missing_hash(id, reason, fingerprint);
                }
                Err(HashError::SessionExpired) => {
                    current.stats.pause = Some(format!("id={id} login required"));
                }
                Err(HashError::Unavailable(reason)) => {
                    current.stats.pause = Some(format!("id={id} {reason}"));
                }
            }
            if current.stats.pause.is_some() {
                pause = current.stats.pause.take();
                break;
            }
        }
        trackers::check(ct)?;
        if !archive || !resolved.is_empty() {
            parser_log::write(
                TRACKER_NAME,
                format!("Hashes saved={} new={new_saved}", resolved.len()),
            );
        }
        for p in &self.pages {
            if p.saved < p.parsed {
                let reason = p
                    .stats
                    .first_error
                    .as_deref()
                    .or(pause.as_deref())
                    .unwrap_or("storage or invalid id");
                parser_log::write(
                    TRACKER_NAME,
                    format!(
                        "Incomplete cat={}{} page={page} parsed={} saved={} cached={} missingHash={} reason={reason}",
                        p.cat,
                        arg.unwrap_or_default(),
                        p.parsed,
                        p.saved,
                        p.stats.cached,
                        p.stats.missing
                    ),
                );
            }
        }
        if let Some(reason) = pause {
            anyhow::bail!("details unavailable: {reason}");
        }
        Ok(())
    }

    pub fn results(&self) -> impl Iterator<Item = (&str, bool)> {
        // read_listing rejects parser misses before a page can enter the batch.
        self.pages
            .iter()
            .map(|p| (p.cat.as_str(), p.saved + p.queued == p.parsed))
    }
}
