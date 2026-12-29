// SPDX-License-Identifier: AGPL-3.0-or-later

//! The same payload can appear on several trackers under different titles.
//! Only its size is shared. Peer counts, dates and URLs belong to the source.

use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_core::parsing::parser_log;
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::{parser, Queue, TRACKER_NAME};

// FileDB stores byte counts as doubles. Above this bound, distinct integer
// sizes could round to the same value.
const MAX_EXACT_SIZE: f64 = (1_u64 << f64::MANTISSA_DIGITS) as f64;

enum Candidate {
    Missing,
    Found {
        tracker: String,
        id: i32,
        bytes: i64,
    },
    Conflict,
}

/// Retain at most one location per hash already in the queue when the
/// regular ID scan started. No second pass over FileDB is necessary.
#[derive(Default)]
pub(in crate::rutracker::metadata) struct Candidates {
    source: String,
    by_hash: HashMap<String, Candidate>,
}

impl Candidates {
    pub(super) fn new(queue: Queue) -> Self {
        Self {
            source: queue.source,
            by_hash: queue
                .items
                .into_values()
                .map(|item| (item.hash, Candidate::Missing))
                .collect(),
        }
    }

    pub(super) fn matches_source(&self, source: &str) -> bool {
        self.source.is_empty() || self.source == source
    }

    pub(super) fn observe(&mut self, id: i32, row: &TorrentDetails) {
        if self.by_hash.is_empty() || !valid_size(row.size) || id <= 0 {
            return;
        }
        let Some(hash) = parser::infohash(&row.magnet) else {
            return;
        };
        let Some(candidate) = self.by_hash.get_mut(&hash) else {
            return;
        };
        let bytes = row.size as i64;
        match candidate {
            Candidate::Missing => {
                *candidate = Candidate::Found {
                    tracker: row.trackerName.clone(),
                    id,
                    bytes,
                };
            }
            Candidate::Found {
                bytes: previous, ..
            } if bytes != *previous => {
                *candidate = Candidate::Conflict;
            }
            _ => {}
        }
    }
}

impl Candidate {
    /// The source may have moved or changed while the index was rebuilding.
    /// Reopen its committed shard before taking the target's write lock.
    fn confirm(&self, target: &str, hash: &str) -> Option<(i64, String)> {
        let Self::Found { tracker, id, bytes } = self else {
            return None;
        };
        let key = fdb::id_index::lookup(tracker, *id)?;
        if key.as_ref() == target || !fdb::master_db().contains_key(key.as_ref()) {
            return None;
        }
        let rows = fdb::read_shard(&fdb::path_db(&key))?;
        matching_size(&rows, hash, None).filter(|(current, _)| current == bytes)
    }
}

fn valid_size(size: f64) -> bool {
    (1.0..MAX_EXACT_SIZE).contains(&size) && size.fract() == 0.0
}

fn matching_size(
    rows: &fdb::ShardMap,
    hash: &str,
    mut found: Option<(i64, String)>,
) -> Option<(i64, String)> {
    for row in rows.values() {
        if !valid_size(row.size) || parser::infohash(&row.magnet).as_deref() != Some(hash) {
            continue;
        }
        let bytes = row.size as i64;
        if let Some((previous, _)) = &found {
            if *previous != bytes {
                return None;
            }
            continue;
        }
        let label = if fdb::size_from_name(&row.sizeName) == bytes {
            row.sizeName.clone()
        } else {
            format!("{bytes} B")
        };
        found = Some((bytes, label));
    }
    found
}

enum Resolution {
    AlreadySized,
    Filled,
}

fn resolve(id: i32, hash: &str, candidate: Option<&Candidate>) -> Option<Resolution> {
    let key = fdb::id_index::lookup(TRACKER_NAME, id)?;
    if !fdb::master_db().contains_key(key.as_ref()) {
        return None;
    }
    let other = candidate.and_then(|hint| hint.confirm(&key, hash));
    let shard = fdb::open_write(&key)?;
    let url = shard.with_db(|rows| {
        rows.iter()
            .find(|(url, row)| {
                row.trackerName.eq_ignore_ascii_case(TRACKER_NAME)
                    && fdb::torrent_id_from_url(TRACKER_NAME, url) == id
                    && parser::infohash(&row.magnet).as_deref() == Some(hash)
            })
            .map(|(url, _)| url.clone())
    })?;
    // The index is only a hint. Check both the target revision and agreement
    // between all matching copies while holding the same write lock.
    let mut resolved = None;
    let changed = shard
        .update_metadata_from_shard(TRACKER_NAME, &url, |rows, stored| {
            if stored.url != url || parser::infohash(&stored.magnet).as_deref() != Some(hash) {
                return false;
            }
            if stored.size > 0.0 {
                resolved = Some(Resolution::AlreadySized);
                return false;
            }
            if matches!(candidate, Some(Candidate::Conflict)) {
                return false;
            }
            let Some((bytes, label)) = matching_size(rows, hash, other) else {
                return false;
            };
            stored.size = bytes as f64;
            stored.sizeName = label;
            true
        })
        .ok()?;
    if changed {
        resolved = Some(Resolution::Filled);
    }
    resolved
}

impl Queue {
    /// Only read buckets for queued IDs, including while HTML is unavailable.
    /// An interrupted pass leaves unresolved tickets and their deadlines intact.
    pub(in crate::rutracker::metadata) async fn fill_local(
        &mut self,
        ct: &CancellationToken,
        candidates: Arc<Candidates>,
    ) -> usize {
        if self.items.is_empty() || ct.is_cancelled() {
            return 0;
        }
        let pending: Vec<_> = self
            .items
            .iter()
            .map(|(&id, retry)| (id, retry.hash.clone()))
            .collect();
        let cancel = ct.child_token();
        let _guard = cancel.clone().drop_guard();
        let task = tokio::task::spawn_blocking(move || {
            let _pace = fdb::pace::scan();
            let mut done = Vec::new();
            for (id, hash) in pending {
                if cancel.is_cancelled() {
                    break;
                }
                if let Some(outcome) = resolve(id, &hash, candidates.by_hash.get(&hash)) {
                    done.push((id, outcome));
                }
            }
            done
        });
        let Ok(done) = task.await else {
            parser_log::write(TRACKER_NAME, "Local size lookup interrupted");
            return 0;
        };
        let mut filled = 0;
        for (id, outcome) in done {
            self.resolved(id);
            filled += usize::from(matches!(outcome, Resolution::Filled));
        }
        filled
    }
}
