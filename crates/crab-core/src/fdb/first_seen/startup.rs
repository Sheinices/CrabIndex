// SPDX-License-Identifier: AGPL-3.0-or-later

//! Parsers and sync may write for many minutes before the first ID scan finishes.
//! Never reserve an unknown hash until historical dates and possible earlier
//! names are known. A pending observation lives in its shard across restarts.

use indexmap::IndexSet;
use once_cell::sync::Lazy;
use parking_lot::Mutex;

use super::{hash_of, resolve_hash, secs, seeded, Hash, Seeder};
use crate::fdb::{open_write, torrent_id_from_url, MASTER_DB};
use crate::log::{self, cat};
use crate::models::{PendingFirstSeen as Pending, TorrentDetails};
use crate::time;

struct Startup {
    importing: bool,
    awaiting_ids: bool,
    replaced: Seeder,
    pending: IndexSet<String>,
}

static STARTUP: Lazy<Mutex<Startup>> = Lazy::new(|| {
    // An empty installation has no old rows to discover. Do not delay its first import.
    let existing = !MASTER_DB.is_empty();
    Mutex::new(Startup {
        importing: existing && !seeded(),
        awaiting_ids: existing,
        replaced: Seeder::default(),
        pending: IndexSet::new(),
    })
});

/// A parser can overwrite the last copy of an old hash before the scan sees it.
pub(in crate::fdb) fn preserve(row: &TorrentDetails) {
    let mut startup = STARTUP.lock();
    if startup.importing {
        startup.replaced.observe(row);
    }
}

pub(in crate::fdb) enum Change<'a> {
    Existing,
    Replacement { redated: bool },
    Insert(Option<&'a TorrentDetails>),
}

fn carried(row: &TorrentDetails) -> Option<Pending> {
    if time::is_min(&row.firstSeen) {
        row.firstSeenPending
    } else {
        Some(Pending::Date(secs(&row.firstSeen)))
    }
}

fn candidate(
    row: &TorrentDetails,
    hash: Hash,
    incoming: &TorrentDetails,
    change: Change<'_>,
) -> Option<Pending> {
    if let Some(hint) = carried(incoming) {
        if incoming.magnet == row.magnet || hash_of(&incoming.magnet) == Some(hash) {
            return Some(hint);
        }
    }

    let topic = || Pending::Date(secs(&row.createTime));
    match change {
        Change::Existing => match row.firstSeenPending {
            Some(pending @ (Pending::Topic(_) | Pending::Date(_))) => Some(pending),
            _ => (!time::is_min(&row.createTime)).then(topic),
        },
        Change::Replacement { redated: true } => Some(topic()),
        Change::Replacement { redated: false } => Some(Pending::Date(secs(&time::now()))),
        Change::Insert(Some(old)) => {
            let previous = hash_of(&old.magnet);
            if previous == Some(hash) {
                return Some(carried(old).unwrap_or_else(topic));
            }
            if previous.is_some() && row.createTime <= old.createTime {
                return Some(Pending::Date(secs(&time::now())));
            }
            Some(topic())
        }
        Change::Insert(None)
            if STARTUP.lock().awaiting_ids
                && torrent_id_from_url(&row.trackerName, &row.url) > 0 =>
        {
            Some(Pending::Topic(secs(&time::now())))
        }
        Change::Insert(None) => Some(topic()),
    }
}

/// Called under the destination shard lock, before the row can become visible.
pub(in crate::fdb) fn stamp(
    key: &str,
    row: &mut TorrentDetails,
    incoming: &TorrentDetails,
    change: Change<'_>,
) -> bool {
    let before = (row.firstSeen, row.firstSeenPending);
    let legacy = matches!(change, Change::Existing)
        && row.firstSeenPending.is_none()
        && time::is_min(&incoming.firstSeen)
        && incoming.firstSeenPending.is_none();
    let proposal = hash_of(&row.magnet)
        .and_then(|hash| candidate(row, hash, incoming, change).map(|pending| (hash, pending)));
    row.firstSeen = time::min();
    row.firstSeenPending = None;
    if let Some((hash, pending)) = proposal {
        let defer = {
            let mut startup = STARTUP.lock();
            let defer =
                startup.importing || (startup.awaiting_ids && matches!(pending, Pending::Topic(_)));
            if defer && !legacy && pending != Pending::Remote {
                startup.pending.insert(key.to_owned());
            }
            defer
        };
        // An unchanged legacy row stays eligible for the seed, even on a retry.
        if legacy && defer {
            return false;
        }
        // A topic with an unresolved ID must wait for the survivor decision.
        let proposed = match pending {
            Pending::Date(s) if !defer => Some(s),
            Pending::Topic(_) if !defer && before.1.is_none() => Some(secs(&row.createTime)),
            _ => None,
        };
        if let Some(stored) = resolve_hash(&hash, proposed) {
            row.firstSeen = stored;
        } else {
            row.firstSeenPending = Some(proposed.map(Pending::Date).unwrap_or(pending));
        }
    }
    before != (row.firstSeen, row.firstSeenPending)
}

/// Confirm after the ID scan, under the same row lock as normal updates.
pub(in crate::fdb) fn complete(row: &mut TorrentDetails, replaced: bool) -> bool {
    let candidate = match row.firstSeenPending {
        Some(Pending::Date(s)) => s,
        Some(Pending::Topic(observed)) if replaced => observed,
        Some(Pending::Topic(_)) => secs(&row.createTime),
        Some(Pending::Remote) | None => return false,
    };
    {
        let startup = STARTUP.lock();
        if startup.importing || startup.awaiting_ids {
            return false;
        }
    }
    let Some(hash) = hash_of(&row.magnet) else {
        return false;
    };
    let Some(stored) = resolve_hash(&hash, Some(candidate)) else {
        return false;
    };
    row.firstSeen = stored;
    row.firstSeenPending = None;
    true
}

/// Collected alongside the normal ID scan. No second full FileDB pass.
pub(in crate::fdb) struct Scan {
    seed: Option<Seeder>,
    recovered: IndexSet<String>,
}

impl Scan {
    pub(in crate::fdb) fn new() -> Self {
        Self {
            seed: (!seeded()).then(Seeder::default),
            recovered: IndexSet::new(),
        }
    }

    pub(in crate::fdb) fn observe(&mut self, key: &str, row: &TorrentDetails) {
        if let Some(seed) = &mut self.seed {
            seed.observe(row);
        }
        if matches!(
            row.firstSeenPending,
            Some(Pending::Topic(_) | Pending::Date(_))
        ) {
            self.recovered.insert(key.to_owned());
        }
    }

    pub(in crate::fdb) fn seed(&mut self) {
        if let Some(mut seed) = self.seed.take() {
            let mut replaced = std::mem::take(&mut STARTUP.lock().replaced);
            seed.items.append(&mut replaced.items);
            seed.confirmed.append(&mut replaced.confirmed);
            seed.finish();
        }
    }

    pub(in crate::fdb) fn finish(self, duplicate: impl Fn(&str, i32) -> bool) {
        let imported = seeded();
        let mut keys = {
            let mut startup = STARTUP.lock();
            startup.awaiting_ids = false;
            startup.importing = !imported;
            if !imported {
                return;
            }
            startup.replaced = Seeder::default();
            std::mem::take(&mut startup.pending)
        };
        keys.extend(self.recovered);
        for key in keys {
            let Some(shard) = open_write(&key) else {
                continue;
            };
            // Duplicate selection must see the original updateTime. Its winner
            // will be confirmed by commit_survivor before the old copy is removed.
            let result = shard.update_dates(|url, row| {
                if row.firstSeenPending.is_none() {
                    return false;
                }
                let id = torrent_id_from_url(&row.trackerName, url);
                !duplicate(&row.trackerName, id) && complete(row, false)
            });
            if let Err(error) = result {
                log::warn(cat::FDB, format!("first-seen retry: {error}"));
            }
        }
    }
}
