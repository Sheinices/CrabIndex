// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Global `(tracker, torrent id) → bucket` index, so a torrent that re-appears under a new
//! name (different bucket) replaces its old row instead of adding a second one.
//!
//! [`add_or_update_core`](super::add_or_update_core) already merges rows with the same id
//! inside one bucket; the buckets differ whenever the parsed name changed (rutor edits titles
//! per episode, kinozal rows imported from jacred had other names). New writes and buckets
//! already scanned at startup are immediately visible. A daily rebuild drops stale entries
//! left by migrations, keeping the previous index available until publication.
//!
//! Each slot stores a 64-bit tracker/id pair and a 32-bit interned bucket ID. During a
//! rebuild, the current and incoming maps share the same interned bucket keys.

use dashmap::DashMap;
use once_cell::sync::Lazy;
use parking_lot::{ReentrantMutex, ReentrantMutexGuard, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::torrent_id_from_url;

static INDEX: Lazy<RwLock<Index>> = Lazy::new(RwLock::default);

// Keep lookup, merge and removal for a single ID together, without holding the
// index across shard I/O. Migrations can enter the destination upsert recursively.
static WRITES: Lazy<[ReentrantMutex<()>; 128]> =
    Lazy::new(|| std::array::from_fn(|_| ReentrantMutex::new(())));

pub(super) fn write_guard(id: i32) -> Option<ReentrantMutexGuard<'static, ()>> {
    (id > 0).then(|| WRITES[id as usize % WRITES.len()].lock())
}

/// Interned bucket keys: index → key and key → index.
static KEYS: Lazy<RwLock<Vec<Arc<str>>>> = Lazy::new(|| RwLock::new(Vec::new()));
static KEY_IDS: Lazy<DashMap<Arc<str>, u32>> = Lazy::new(DashMap::new);

#[derive(Default)]
struct Index {
    rows: HashMap<u64, u32>,
    ready: bool,
    scan: Option<Scan>,
}

#[derive(Default)]
struct Scan {
    rows: HashMap<u64, u32>,
    // A write made while reading the snapshot wins over a later read of an
    // older bucket. A forgotten slot must not be resurrected by the scan.
    written: HashSet<u64>,
    duplicates: HashMap<u64, Duplicate>,
}

// A panicking observer or shard reader must not leave the index in a
// permanent "scan in progress" state. Keep the published map and live writes.
struct ScanGuard {
    published: bool,
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        if !self.published {
            let abandoned = INDEX.write().scan.take();
            drop(abandoned);
        }
    }
}

impl Scan {
    fn observe(&mut self, tracker: &str, id: i32, bucket: u32, live: bool) {
        let slot = slot(tracker, id);
        let previous = self.rows.get(&slot).copied();
        if live {
            self.written.insert(slot);
        }
        if live || !self.written.contains(&slot) {
            self.rows.insert(slot, bucket);
        }
        let Some(old) = previous.filter(|&old| old != bucket) else {
            return;
        };
        let duplicate = self.duplicates.entry(slot).or_insert_with(|| Duplicate {
            tracker: tracker.to_ascii_lowercase(),
            id,
            keys: Vec::new(),
        });
        for key in [old, bucket].into_iter().filter_map(key_of) {
            if !duplicate.keys.contains(&key) {
                duplicate.keys.push(key);
            }
        }
    }
}

impl Index {
    fn lookup(&self, slot: u64) -> Option<u32> {
        self.rows
            .get(&slot)
            .or_else(|| self.scan.as_ref()?.rows.get(&slot))
            .copied()
    }

    fn record(&mut self, tracker: &str, id: i32, bucket: u32) {
        self.rows.insert(slot(tracker, id), bucket);
        if let Some(scan) = &mut self.scan {
            scan.observe(tracker, id, bucket, true);
        }
    }

    fn forget(&mut self, slot: u64) {
        self.rows.remove(&slot);
        if let Some(scan) = &mut self.scan {
            scan.rows.remove(&slot);
            scan.duplicates.remove(&slot);
            scan.written.insert(slot);
        }
    }
}

fn fnv32(s: &str) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    h
}

fn slot(tracker: &str, id: i32) -> u64 {
    ((fnv32(&tracker.to_ascii_lowercase()) as u64) << 32) | (id as u32 as u64)
}

/// Stable within this process. Statistics share the same compact shard IDs.
pub fn intern(key: &str) -> u32 {
    if let Some(i) = KEY_IDS.get(key) {
        return *i;
    }
    let mut keys = KEYS.write();
    if let Some(i) = KEY_IDS.get(key) {
        return *i;
    }
    let arc: Arc<str> = Arc::from(key);
    let i = keys.len() as u32;
    keys.push(arc.clone());
    KEY_IDS.insert(arc, i);
    i
}

fn key_of(i: u32) -> Option<Arc<str>> {
    KEYS.read().get(i as usize).cloned()
}

/// A partial index can already answer lookups for known rows during startup.
pub fn is_ready() -> bool {
    INDEX.read().ready
}

pub fn len() -> usize {
    INDEX.read().rows.len()
}

pub fn record(tracker: &str, id: i32, key: &str) {
    if id <= 0 || key.is_empty() {
        return;
    }
    let bucket = intern(key);
    INDEX.write().record(tracker, id, bucket);
}

pub fn lookup(tracker: &str, id: i32) -> Option<Arc<str>> {
    if id <= 0 {
        return None;
    }
    let bucket = INDEX.read().lookup(slot(tracker, id))?;
    key_of(bucket)
}

pub fn forget(tracker: &str, id: i32) {
    INDEX.write().forget(slot(tracker, id));
}

/// One torrent id found in several buckets during [`build`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Duplicate {
    pub tracker: String,
    pub id: i32,
    pub keys: Vec<Arc<str>>,
}

/// Full scan of the FileDB: returns the number of indexed rows and every `(tracker, id)` that
/// sits in more than one bucket, i.e. duplicates that slipped in while the index was not ready
/// (rows written in the first minutes after a start) - [`super::dedupe_ids`] removes them. A
/// second concurrent call returns immediately with `(0, [])`.
pub fn build() -> (usize, Vec<Duplicate>) {
    build_with(|_, _| {})
}

/// Let background maintenance collect bounded repair candidates during the
/// existing scan. The callback runs without holding shard or index locks.
pub fn build_with(
    mut observe: impl FnMut(i32, &crate::models::TorrentDetails),
) -> (usize, Vec<Duplicate>) {
    {
        let mut index = INDEX.write();
        if index.scan.is_some() {
            return (0, Vec::new());
        }
        index.scan = Some(Scan {
            rows: HashMap::with_capacity(index.rows.len()),
            ..Scan::default()
        });
    }
    let mut guard = ScanGuard { published: false };
    let _pace = super::pace::scan();
    let mut n = 0usize;
    // rows that predate the first-seen store are imported by the first scan
    let mut seeder = (!super::first_seen::seeded()).then(super::first_seen::Seeder::default);
    for (key, _) in super::master_db_snapshot() {
        let bucket = intern(&key);
        for (url, t) in super::open_read(&key, false, false) {
            if let Some(seeder) = seeder.as_mut() {
                seeder.add(&t.magnet, &t.createTime);
            }
            if t.trackerName.is_empty() {
                continue;
            }
            let id = torrent_id_from_url(&t.trackerName, &url);
            if id > 0 {
                n += 1;
                observe(id, &t);
                // No index lock is held during disk reads or ID extraction.
                let _guard = write_guard(id);
                let mut index = INDEX.write();
                let scan = index.scan.as_mut().expect("active FileDB scan");
                scan.observe(&t.trackerName, id, bucket, false);
            }
        }
    }
    if let Some(seeder) = seeder {
        seeder.finish();
    }

    // Publish atomically. Dropping millions of previous entries must not
    // block readers, and there is no clear/repopulate window for lost writes.
    let mut index = INDEX.write();
    let scan = index.scan.take().expect("active FileDB scan");
    let previous = std::mem::replace(&mut index.rows, scan.rows);
    index.ready = true;
    guard.published = true;
    drop(index);
    drop(previous);
    (n, scan.duplicates.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_during_a_scan_are_visible_and_reconciled_in_both_orders() {
        let old = intern("old:old");
        let new = intern("new:new");
        let mut index = Index {
            scan: Some(Scan::default()),
            ..Default::default()
        };
        let tracker = "rutracker";
        let first = slot(tracker, 1);
        let second = slot(tracker, 2);

        index.record(tracker, 1, new);
        let scan = index.scan.as_mut().unwrap();
        scan.observe(tracker, 1, old, false);
        scan.observe(tracker, 2, old, false);
        assert_eq!(index.lookup(first), Some(new));
        assert_eq!(index.lookup(second), Some(old));
        index.record(tracker, 2, new);
        index.forget(slot(tracker, 3));
        let mut scan = index.scan.unwrap();
        scan.observe(tracker, 3, old, false);
        assert_eq!(scan.rows.len(), 2);
        assert_eq!(scan.duplicates.len(), 2);
        for id in [first, second] {
            assert_eq!(scan.rows[&id], new);
            assert_eq!(scan.duplicates[&id].keys.len(), 2);
        }
    }

    #[test]
    fn record_lookup_and_intern() {
        record("Rutor", 405179, "друзья:друзья");
        record("rutor", 405179, "друзья:друзья1939");
        assert_eq!(
            lookup("rutor", 405179).as_deref(),
            Some("друзья:друзья1939")
        );
        assert_eq!(lookup("kinozal", 405179), None);
        assert_eq!(intern("друзья:друзья"), intern("друзья:друзья"));
        forget("rutor", 405179);
        assert_eq!(lookup("rutor", 405179), None);
        record("x", 0, "k");
        assert_eq!(lookup("x", 0), None);
    }
}
