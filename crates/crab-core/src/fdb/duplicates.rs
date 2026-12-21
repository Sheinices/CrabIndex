// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reconcile cross-bucket copies found by a scan or a reactivated shard.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use super::{id_index, open_read, open_write, remove_urls, size_from_name};
use super::{save_changes_to_file, torrent_id_from_url, MASTER_DB};
use crate::log::{self, cat};
use crate::models::{PendingFirstSeen, TorrentDetails};
use crate::util::{is_blank, magnet_xt_hash};

/// A partial update or migration can hold the incoming ID's lock across
/// several writes. Never take a second ID's lock until that operation ends.
pub(super) fn with_reactivations<R>(write: impl FnOnce(&mut Vec<String>) -> R) -> R {
    let mut keys = Vec::new();
    let result = write(&mut keys);
    for key in keys {
        reconcile_shard(&key);
    }
    result
}

fn reconcile_shard(key: &str) {
    let Some(shard) = open_write(key) else {
        return;
    };
    let ids = shard.with_db(|rows| {
        rows.iter()
            .filter_map(|(url, row)| {
                let id = torrent_id_from_url(&row.trackerName, url);
                (id > 0).then(|| (row.trackerName.clone(), id, url.clone()))
            })
            .collect::<Vec<_>>()
    });
    let key: Arc<str> = Arc::from(key);
    for (tracker, id, url) in ids {
        let _guard = id_index::write_guard(id);
        // A concurrent rename may already have moved this row.
        if !MASTER_DB.contains_key(key.as_ref())
            || !shard.with_db(|rows| rows.get(&url).is_some_and(|row| row.trackerName == tracker))
        {
            continue;
        }
        if let Some(previous) = id_index::lookup(&tracker, id).filter(|old| *old != key) {
            reconcile_locked(&id_index::Duplicate {
                tracker,
                id,
                keys: vec![previous, key.clone()],
            });
        } else {
            // Notify an in-progress scan even if the previous index already
            // points here. Its masterDb snapshot may not include this key.
            id_index::record(&tracker, id, &key);
        }
    }
}

struct Candidate {
    key: Arc<str>,
    url: String,
    row: TorrentDetails,
    hash: Option<String>,
}

fn current_copies(duplicate: &id_index::Duplicate) -> Vec<Candidate> {
    let mut keys = duplicate.keys.clone();
    if let Some(key) = id_index::lookup(&duplicate.tracker, duplicate.id) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    let mut copies = Vec::new();
    for key in keys {
        if !MASTER_DB.contains_key(key.as_ref()) {
            continue;
        }
        for (url, row) in open_read(&key, false, false) {
            if row.trackerName.eq_ignore_ascii_case(&duplicate.tracker)
                && torrent_id_from_url(&duplicate.tracker, &url) == duplicate.id
            {
                copies.push(Candidate {
                    key: key.clone(),
                    url,
                    hash: magnet_xt_hash(&row.magnet),
                    row,
                });
            }
        }
    }
    copies
}

// Atom omits size and peer counts. Only a verified copy of the exact same
// revision can supply those fields. A populated listing may legitimately have
// zero seeds, so never overwrite its counters with older ones.
fn restore_metadata(row: &mut TorrentDetails, hash: &str, older: &[Candidate]) -> bool {
    let mut changed = false;
    for copy in older.iter().filter(|c| c.hash.as_deref() == Some(hash)) {
        let old = &copy.row;
        if row.size <= 0.0 {
            if row.sid == 0 && row.pir == 0 && (old.sid > 0 || old.pir > 0) {
                row.sid = old.sid;
                row.pir = old.pir;
                changed = true;
            }
            let bytes = size_from_name(&old.sizeName);
            if bytes > 0 {
                row.size = if old.size > 0.0 {
                    old.size
                } else {
                    bytes as f64
                };
                row.sizeName.clone_from(&old.sizeName);
                changed = true;
            } else if old.size > 0.0 {
                row.size = old.size;
                row.sizeName = format!("{} B", old.size as i64);
                changed = true;
            }
        }
        if row.ffprobe.is_none() && old.ffprobe.is_some() {
            row.ffprobe.clone_from(&old.ffprobe);
            row.ffprobe_tryingdata = 0;
            changed = true;
        }
    }
    changed
}

fn commit_survivor(keep: &Candidate, older: &[Candidate]) -> bool {
    let Some(shard) = open_write(&keep.key) else {
        return false;
    };
    let mut confirmed = false;
    let result = shard.update_metadata(&keep.row.trackerName, &keep.url, |row| {
        if row.magnet != keep.row.magnet || row.updateTime != keep.row.updateTime {
            return false;
        }
        confirmed = true;
        let Some(hash) = keep.hash.as_deref() else {
            return false;
        };
        let replaced = older.iter().any(|copy| {
            copy.hash.as_ref().is_some_and(|previous| previous != hash)
                && row.createTime <= copy.row.createTime
        });
        let stamped = super::first_seen::complete(row, replaced);
        if !stamped && matches!(keep.row.firstSeenPending, Some(PendingFirstSeen::Topic(_))) {
            // The old topic is the only evidence of a replacement. Keep it
            // until the new observation can be committed.
            confirmed = false;
            return false;
        }
        restore_metadata(row, hash, older) || stamped
    });
    confirmed && result.is_ok() && shard.flush_changes()
}

/// Keep the newest usable revision. Persist recovered metadata before removing
/// any source rows so a failed write leaves every copy available for retry.
pub fn dedupe_ids(dups: &[id_index::Duplicate]) -> usize {
    let mut removed = 0;
    for duplicate in dups {
        let _guard = id_index::write_guard(duplicate.id);
        removed += reconcile_locked(duplicate);
    }
    if removed > 0 {
        save_changes_to_file();
    }
    removed
}

// Inline repairs leave masterDb dirty for the normal flush, like a rename.
// Only the background scan should force a full masterDb snapshot.
fn reconcile_locked(duplicate: &id_index::Duplicate) -> usize {
    let mut copies = current_copies(duplicate);
    copies.sort_by_key(|copy| {
        Reverse((
            copy.hash.is_some(),
            !is_blank(&copy.row.magnet),
            copy.row.updateTime,
        ))
    });
    let Some((keep, older)) = copies.split_first() else {
        return 0;
    };
    if (!older.is_empty() || keep.row.firstSeenPending.is_some()) && !commit_survivor(keep, older) {
        log::warn(
            cat::FDB,
            format!(
                "Deferred duplicate cleanup for {} ID {}",
                duplicate.tracker, duplicate.id
            ),
        );
        return 0;
    }

    let mut removed = 0;
    let mut per_key: HashMap<_, Vec<_>> = HashMap::new();
    for copy in older {
        per_key.entry(&copy.key).or_default().push(copy.url.clone());
    }
    for (key, urls) in per_key {
        removed += remove_urls(key, &urls);
    }
    id_index::record(&duplicate.tracker, duplicate.id, &keep.key);
    removed
}
