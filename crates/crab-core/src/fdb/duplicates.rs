// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reconcile cross-bucket copies after the FileDB ID scan.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use super::{id_index, open_read, open_write, remove_urls, size_from_name};
use super::{save_changes_to_file, torrent_id_from_url, MASTER_DB};
use crate::log::{self, cat};
use crate::models::TorrentDetails;
use crate::util::{is_blank, magnet_xt_hash};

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
        restore_metadata(row, hash, older)
    });
    confirmed && result.is_ok() && shard.flush_changes()
}

/// Keep the newest usable revision. Persist recovered metadata before removing
/// any source rows so a failed write leaves every copy available for retry.
pub fn dedupe_ids(dups: &[id_index::Duplicate]) -> usize {
    let mut removed = 0;
    for duplicate in dups {
        let _guard = id_index::write_guard(duplicate.id);
        let mut copies = current_copies(duplicate);
        if copies.len() < 2 {
            continue;
        }
        copies.sort_by_key(|copy| {
            Reverse((
                copy.hash.is_some(),
                !is_blank(&copy.row.magnet),
                copy.row.updateTime,
            ))
        });
        let (keep, older) = copies.split_first().unwrap();
        if !commit_survivor(keep, older) {
            log::warn(
                cat::FDB,
                format!(
                    "Deferred duplicate cleanup for {} ID {}",
                    duplicate.tracker, duplicate.id
                ),
            );
            continue;
        }

        let mut per_key: HashMap<_, Vec<_>> = HashMap::new();
        for copy in older {
            per_key.entry(&copy.key).or_default().push(copy.url.clone());
        }
        for (key, urls) in per_key {
            removed += remove_urls(key, &urls);
        }
        id_index::record(&duplicate.tracker, duplicate.id, &keep.key);
    }
    if removed > 0 {
        save_changes_to_file();
    }
    removed
}
