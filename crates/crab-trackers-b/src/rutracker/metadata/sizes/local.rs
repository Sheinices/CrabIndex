// SPDX-License-Identifier: AGPL-3.0-or-later

//! The same payload can appear on several trackers in one active bucket.
//! Only its size is shared. Peer counts, dates and URLs belong to the source.

use crab_core::fdb;
use crab_core::parsing::parser_log;
use tokio_util::sync::CancellationToken;

use super::{parser, Queue, TRACKER_NAME};

// FileDB stores byte counts as doubles. Above this bound, distinct integer
// sizes could round to the same value.
const MAX_EXACT_SIZE: f64 = (1_u64 << f64::MANTISSA_DIGITS) as f64;

fn matching_size(rows: &fdb::ShardMap, hash: &str) -> Option<(i64, String)> {
    let mut found = None;
    for row in rows.values() {
        if !(1.0..MAX_EXACT_SIZE).contains(&row.size)
            || row.size.fract() != 0.0
            || parser::infohash(&row.magnet).as_deref() != Some(hash)
        {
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

fn resolve(id: i32, hash: &str) -> Option<Resolution> {
    let key = fdb::id_index::lookup(TRACKER_NAME, id)?;
    if !fdb::master_db().contains_key(key.as_ref()) {
        return None;
    }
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
            let Some((bytes, label)) = matching_size(rows, hash) else {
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
    pub(crate) async fn fill_local(&mut self, ct: &CancellationToken) -> usize {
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
                if let Some(outcome) = resolve(id, &hash) {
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
