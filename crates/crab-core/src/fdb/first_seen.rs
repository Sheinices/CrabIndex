// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Write-once `infohash → first seen` store.
//!
//! Trackers keep the topic date when a release is re-uploaded (new episode, new infohash), so
//! `createTime` cannot tell when a given torrent appeared. This store answers that, and it is
//! the single authority: the first confirmed observation of an infohash fixes its time, every
//! later caller gets the same answer whatever parser, tracker, bucket or run asks.
//! `TorrentDetails::firstSeen` is only a copy of that answer.
//!
//! Layout: `Data/firstseen/{first 12 bits of the hash as 3 hex digits}`, each file a sequence
//! of 24-byte records (20-byte hash, u32 LE unix seconds), append-only. A lookup reads
//! one small file (about 600 records per 2.3 M torrents). During startup, only buckets
//! with provisional writes need to be revisited after the background scan.

mod startup;

pub(super) use startup::{complete, preserve, stamp, Change, Scan};

use chrono::{DateTime, TimeZone, Utc};
use parking_lot::Mutex;
use std::io::{Seek, SeekFrom, Write};

use crate::log::{self, cat};
use crate::models::TorrentDetails;
use crate::{time, util};

const DIR: &str = "Data/firstseen";
const SEEDED: &str = ".seeded";
const HASH: usize = 20;
const REC: usize = HASH + 4;

type Hash = [u8; HASH];

static LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

fn hash_of(magnet: &str) -> Option<Hash> {
    let hex = util::magnet_xt_hash(magnet)?;
    let mut hash = [0; HASH];
    hex::decode_to_slice(hex, &mut hash).ok()?;
    Some(hash)
}

fn bucket(h: &Hash) -> usize {
    ((h[0] as usize) << 4) | (h[1] as usize >> 4)
}

fn path(dir: &str, bucket: usize) -> String {
    format!("{dir}/{bucket:03x}")
}

fn secs(dt: &DateTime<Utc>) -> u32 {
    let now = time::now().timestamp();
    let s = if time::is_min(dt) {
        now
    } else {
        dt.timestamp().min(now)
    };
    s.clamp(1, u32::MAX as i64) as u32
}

fn date(secs: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(secs as i64, 0)
        .single()
        .unwrap_or_else(time::min)
}

/// Whole records of a bucket file; a torn tail (crash mid-append) is ignored.
fn read(path: &str) -> std::io::Result<Vec<u8>> {
    let mut data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    data.truncate(data.len() / REC * REC);
    Ok(data)
}

fn find(data: &[u8], h: &Hash) -> Option<u32> {
    data.chunks_exact(REC)
        .find(|r| r[..HASH] == h[..])
        .map(|r| u32::from_le_bytes([r[HASH], r[HASH + 1], r[HASH + 2], r[HASH + 3]]))
}

/// Append after the last whole record, overwriting a torn tail.
fn append(dir: &str, path: &str, valid_len: usize, records: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    f.set_len(valid_len as u64)?;
    f.seek(SeekFrom::End(0))?;
    f.write_all(records)
}

fn lookup_or_insert(dir: &str, h: &Hash, candidate: Option<u32>) -> std::io::Result<Option<u32>> {
    let b = bucket(h);
    let _guard = LOCKS[b % LOCKS.len()].lock();
    let path = path(dir, b);
    let data = read(&path)?;
    if let Some(stored) = find(&data, h) {
        return Ok(Some(stored));
    }
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    let mut rec = [0u8; REC];
    rec[..HASH].copy_from_slice(h);
    rec[HASH..].copy_from_slice(&candidate.to_le_bytes());
    append(dir, &path, data.len(), &rec)?;
    Ok(Some(candidate))
}

fn resolve_hash(hash: &Hash, candidate: Option<u32>) -> Option<DateTime<Utc>> {
    match lookup_or_insert(DIR, hash, candidate) {
        Ok(stored) => stored.map(date),
        Err(error) => {
            log::error(cat::FDB, format!("first-seen store: {error}"));
            None
        }
    }
}

/// Record a confirmed candidate for a v1 magnet, or return the existing date.
/// FileDB writes go through the startup checks in `stamp` first.
pub fn resolve(magnet: &str, candidate: DateTime<Utc>) -> Option<DateTime<Utc>> {
    resolve_hash(&hash_of(magnet)?, Some(secs(&candidate)))
}

/// True once the rows that predate the store were imported by a [`Seeder`].
pub fn seeded() -> bool {
    std::path::Path::new(DIR).join(SEEDED).exists()
}

/// A restored firstSeen is authoritative. Where only legacy topic dates exist,
/// the latest one is the closest estimate for a torrent replaced in place.
/// Keep the large legacy import at 24 bytes per entry.
#[derive(Default)]
pub struct Seeder {
    items: Vec<(Hash, u32)>,
    confirmed: Vec<(Hash, u32)>,
}

impl Seeder {
    pub(super) fn observe(&mut self, row: &TorrentDetails) {
        // A live write must not become its own historical evidence on restart.
        if row.firstSeenPending.is_some() {
            return;
        }
        if !time::is_min(&row.firstSeen) {
            if let Some(h) = hash_of(&row.magnet) {
                self.confirmed.push((h, secs(&row.firstSeen)));
            }
        } else {
            self.add(&row.magnet, &row.createTime);
        }
    }

    pub fn add(&mut self, magnet: &str, create_time: &DateTime<Utc>) {
        if time::is_min(create_time) {
            return;
        }
        if let Some(h) = hash_of(magnet) {
            self.items.push((h, secs(create_time)));
        }
    }

    /// Returns the number of infohashes written.
    pub fn finish(self) -> usize {
        match self.finish_in(DIR) {
            Ok(n) => n,
            Err(e) => {
                log::error(cat::FDB, format!("first-seen seed: {e}"));
                0
            }
        }
    }

    fn finish_in(self, dir: &str) -> std::io::Result<usize> {
        // When rebuilding from a backup, install confirmed dates before estimates.
        // The store is append-only, so existing answers take precedence over both.
        let confirmed = Self::write_groups(dir, self.confirmed, true)?;
        let estimates = Self::write_groups(dir, self.items, false)?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(std::path::Path::new(dir).join(SEEDED), b"")?;
        Ok(confirmed + estimates)
    }

    fn write_groups(
        dir: &str,
        mut items: Vec<(Hash, u32)>,
        confirmed: bool,
    ) -> std::io::Result<usize> {
        if confirmed {
            items.sort_unstable();
        } else {
            items.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        }
        items.dedup_by_key(|(h, _)| *h);
        let mut written = 0;
        for group in items.chunk_by(|a, b| bucket(&a.0) == bucket(&b.0)) {
            let b = bucket(&group[0].0);
            let _guard = LOCKS[b % LOCKS.len()].lock();
            let path = path(dir, b);
            let data = read(&path)?;
            let known: std::collections::HashSet<&[u8]> =
                data.chunks_exact(REC).map(|r| &r[..HASH]).collect();
            let mut out = Vec::new();
            for (h, s) in group {
                if !known.contains(&h[..]) {
                    out.extend_from_slice(h);
                    out.extend_from_slice(&s.to_le_bytes());
                }
            }
            if !out.is_empty() {
                append(dir, &path, data.len(), &out)?;
                written += out.len() / REC;
            }
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_in(dir: &str, h: &Hash, candidate: u32) -> std::io::Result<u32> {
        lookup_or_insert(dir, h, Some(candidate)).map(Option::unwrap)
    }

    fn tmp(name: &str) -> String {
        let dir =
            std::env::temp_dir().join(format!("crab-firstseen-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn h(first: u8, last: u8) -> Hash {
        let mut h = [7u8; HASH];
        h[0] = first;
        h[HASH - 1] = last;
        h
    }

    #[test]
    fn first_writer_wins_and_survives_a_torn_tail() {
        let dir = tmp("resolve");
        assert_eq!(resolve_in(&dir, &h(1, 1), 100).unwrap(), 100);
        assert_eq!(resolve_in(&dir, &h(1, 1), 999).unwrap(), 100);
        // same bucket, other hash
        assert_eq!(resolve_in(&dir, &h(1, 2), 200).unwrap(), 200);

        let p = path(&dir, bucket(&h(1, 1)));
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&[9u8; 5]).unwrap();
        drop(f);
        assert_eq!(resolve_in(&dir, &h(1, 3), 300).unwrap(), 300);
        assert_eq!(std::fs::metadata(&p).unwrap().len() as usize, 3 * REC);
        assert_eq!(resolve_in(&dir, &h(1, 1), 1).unwrap(), 100);
        assert_eq!(resolve_in(&dir, &h(1, 2), 1).unwrap(), 200);
        assert_eq!(resolve_in(&dir, &h(1, 3), 1).unwrap(), 300);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn seed_keeps_the_latest_date_and_never_overwrites() {
        let dir = tmp("seed");
        assert_eq!(resolve_in(&dir, &h(2, 1), 500).unwrap(), 500);
        let seeder = Seeder {
            items: vec![
                (h(2, 1), 10),
                (h(2, 2), 40),
                (h(2, 2), 80),
                (h(2, 2), 60),
                (h(3, 1), 70),
            ],
            ..Default::default()
        };
        assert_eq!(seeder.finish_in(&dir).unwrap(), 2);
        assert_eq!(resolve_in(&dir, &h(2, 1), 1).unwrap(), 500);
        assert_eq!(resolve_in(&dir, &h(2, 2), 1).unwrap(), 80);
        assert_eq!(resolve_in(&dir, &h(3, 1), 1).unwrap(), 70);
        assert!(std::path::Path::new(&dir).join(SEEDED).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
