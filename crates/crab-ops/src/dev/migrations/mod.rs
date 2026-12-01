// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! One-off FileDB data migrations exposed under `/dev/*`.

pub mod aniliberty;
pub mod animelayer;
pub mod cleanup;
pub mod domain_dups;
pub mod names;
pub mod parsers;
pub mod rutracker_names;
pub mod serial_types;
pub mod slug_dups;

use crab_core::fdb;
use crab_core::models::TorrentDetails;

/// Rebuild the fast search index, ignoring failures.
pub fn try_rebuild_fast_db() {
    let _ = std::panic::catch_unwind(crab_core::index::rebuild);
}

/// Move rows into their new buckets (after the source shard dropped them).
pub(crate) fn migrate_all(source: &fdb::FileDb, list: Vec<(TorrentDetails, String)>) -> i64 {
    let mut migrated = 0;
    for (row, key) in list {
        if source.migrate_or_restore(row, &key) {
            migrated += 1;
        }
    }
    migrated
}
