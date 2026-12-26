// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! FileDB - gzip JSON shards under `Data/fdb/` keyed by `search_name:search_originalname`,
//! plus the in-memory `masterDb` index persisted to `Data/masterDb.bz`.
//!
//! Shards are gzip'd JSON; an existing `Data/` directory in this format is used as-is.
//!
//! Usage from parsers:
//! ```ignore
//! crab_core::fdb::add_or_update(&torrents);                       // bulk upsert
//! crab_core::fdb::add_or_update_async(items, fdb::by_url, |t, cached| async { Some(t) }).await
//! if let Some(w) = crab_core::fdb::open_write(&key) {
//!     w.add_or_update(&t);
//! }
//! ```

mod details;
mod duplicates;
pub mod first_seen;
pub mod id_index;
mod jsonstream;
mod master;
pub mod pace;
mod url_ids;

pub use details::{all_voices, rus_voices, size_from_name, ukr_voices, update_full_details};
pub use duplicates::dedupe_ids;
pub use jsonstream::{read_gz_json, write_gz_json};
pub use master::*;
pub use url_ids::{register_id_extractor, torrent_id_from_url, IdExtractor};

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use crate::log::{self, cat};
use crate::models::TorrentDetails;
use crate::util::{is_blank, magnet_xt_hash, search_name, search_name_or_empty};
use crate::{conf, time};

/// Shard contents: url → row (insertion ordered).
pub type ShardMap = IndexMap<String, TorrentDetails>;

/// One opened shard.
pub struct FileDb {
    key: String,
    inner: Mutex<ShardState>,
}

#[derive(Clone)]
struct ShardState {
    db: ShardMap,
    savechanges: bool,
}

/// Open-shard cache entry.
pub struct WriteTask {
    pub db: Arc<FileDb>,
    pub lastread: Mutex<DateTime<Utc>>,
    pub create: DateTime<Utc>,
    pub countread: AtomicI32,
    pub openconnection: AtomicI32,
}

pub(crate) static OPEN_WRITE_TASK: Lazy<DashMap<String, Arc<WriteTask>>> = Lazy::new(DashMap::new);

// Only the statistics worker subscribes. A write during a refresh is picked
// up on the next pass, including writes that leave masterDb.fileTime intact.
static STATS_CHANGES: Mutex<Option<HashSet<String>>> = parking_lot::const_mutex(None);

/// Drain committed changes and atomically select whether to collect the next batch.
pub fn take_stats_changes(enabled: bool) -> HashSet<String> {
    let next = enabled.then(HashSet::new);
    std::mem::replace(&mut *STATS_CHANGES.lock(), next).unwrap_or_default()
}

fn note_stats_change(key: &str) {
    if let Some(changes) = STATS_CHANGES.lock().as_mut() {
        changes.insert(key.to_owned());
    }
}

/// Read a shard file, skipping `null` or malformed rows instead of failing the whole shard.
pub fn read_shard(path: &str) -> Option<ShardMap> {
    if let Some(m) = read_gz_json::<IndexMap<String, Option<TorrentDetails>>>(path) {
        return Some(
            m.into_iter()
                .filter_map(|(k, v)| v.map(|t| (k, t)))
                .collect(),
        );
    }
    let raw = read_gz_json::<IndexMap<String, serde_json::Value>>(path)?;
    Some(
        raw.into_iter()
            .filter(|(_, v)| v.is_object())
            .filter_map(|(k, v)| {
                serde_json::from_value::<TorrentDetails>(v)
                    .ok()
                    .map(|t| (k, t))
            })
            .collect(),
    )
}

/// Compute the path without creating directories during an integrity check.
pub fn shard_path(key: &str, levels: i32) -> String {
    let md5key = crate::util::md5(key);
    if levels == 2 {
        format!("Data/fdb/{}/{}", &md5key[..2], &md5key[2..])
    } else {
        format!("Data/fdb/{}/{md5key}", &md5key[..1])
    }
}

pub fn path_db(key: &str) -> String {
    let path = shard_path(key, conf().fdbPathLevels);
    if let Some(dir) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    path
}

/// Bucket key for name/originalname.
pub fn key_db(name: &str, originalname: &str) -> String {
    let mut sn = search_name_or_empty(name);
    let mut so = search_name_or_empty(originalname);
    if sn.is_empty() {
        sn = so.clone();
    }
    if so.is_empty() {
        so = sn.clone();
    }
    format!("{sn}:{so}")
}

pub fn key_for_torrent(name: &str, originalname: &str) -> String {
    key_db(name, originalname)
}

pub fn path_for_key(key: &str) -> String {
    path_db(key)
}

impl FileDb {
    fn load(key: &str) -> Option<FileDb> {
        let path = path_db(key);
        pace::before_read();
        let rows =
            match jsonstream::try_read_gz_json::<IndexMap<String, Option<TorrentDetails>>>(&path) {
                Ok(rows) => rows
                    .into_iter()
                    .filter_map(|(k, row)| row.map(|t| (k, t)))
                    .collect(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => ShardMap::new(),
                Err(error) => {
                    log::error(
                        cat::FDB,
                        format!("Cannot open shard for writing: {path}: {error}"),
                    );
                    return None;
                }
            };
        Some(FileDb {
            key: key.to_string(),
            inner: Mutex::new(ShardState {
                db: rows,
                savechanges: false,
            }),
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Copy of the shard (never expose the live map to concurrent readers).
    pub fn snapshot(&self) -> ShardMap {
        self.inner.lock().db.clone()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().db.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Run a closure with mutable access to the live map. Call [`FileDb::mark_changed`]
    /// (or return true) to persist.
    pub fn with_db<R>(&self, f: impl FnOnce(&mut ShardMap) -> R) -> R {
        let mut g = self.inner.lock();
        f(&mut g.db)
    }

    /// Like `with_db` but marks the shard dirty when the closure returns true.
    pub fn modify(&self, f: impl FnOnce(&mut ShardMap) -> bool) -> bool {
        let mut g = self.inner.lock();
        let changed = f(&mut g.db);
        if changed {
            g.savechanges = true;
        }
        changed
    }

    /// Commit a metadata-only change to one existing URL. A failed write must
    /// leave both the cache and the sync cursor at the previous revision.
    pub fn update_metadata(
        &self,
        tracker: &str,
        url: &str,
        update: impl FnOnce(&mut TorrentDetails) -> bool,
    ) -> std::io::Result<bool> {
        self.update_metadata_from_shard(tracker, url, |_, row| update(row))
    }

    /// Validate other rows in the same bucket and commit against that exact
    /// snapshot. The callback runs under the shard lock and must not reopen it.
    pub fn update_metadata_from_shard(
        &self,
        tracker: &str,
        url: &str,
        update: impl FnOnce(&ShardMap, &mut TorrentDetails) -> bool,
    ) -> std::io::Result<bool> {
        let _guard = id_index::write_guard(torrent_id_from_url(tracker, url));
        let mut state = self.inner.lock();
        // A delayed metadata request must not bring a retired bucket back.
        if !MASTER_DB.contains_key(&self.key) {
            return Ok(false);
        }
        let Some(row) = state
            .db
            .get(url)
            .filter(|row| row.trackerName.eq_ignore_ascii_case(tracker))
        else {
            return Ok(false);
        };
        let mut candidate = row.clone();
        if !update(&state.db, &mut candidate) {
            return Ok(false);
        }
        let now = time::now();
        candidate.updateTime = now;
        let previous = std::mem::replace(&mut state.db[url], candidate);
        if let Err(error) = jsonstream::try_write_gz_json(&path_db(&self.key), &state.db) {
            state.db.insert(url.to_owned(), previous);
            return Err(error);
        }
        state.savechanges = false;
        note_stats_change(&self.key);
        set_shard(&self.key, now);
        Ok(true)
    }

    /// Apply independent date confirmations in one shard write. The predicate
    /// must not read other shards or change the identity of any row.
    fn update_dates(
        &self,
        confirm: impl Fn(&str, &mut TorrentDetails) -> bool,
    ) -> std::io::Result<()> {
        let mut state = self.inner.lock();
        if !MASTER_DB.contains_key(&self.key) {
            return Ok(());
        }
        let mut next = state.db.clone();
        let now = time::now();
        let mut changed = false;
        for (url, row) in &mut next {
            if confirm(url, row) {
                row.updateTime = now;
                changed = true;
            }
        }
        if changed {
            jsonstream::try_write_gz_json(&path_db(&self.key), &next)?;
            state.db = next;
            state.savechanges = false;
            note_stats_change(&self.key);
            add_or_update_master_db(&self.key, now);
        }
        Ok(())
    }

    pub fn mark_changed(&self) {
        self.inner.lock().savechanges = true;
    }

    pub fn save_changes_if_needed(&self) {
        self.flush_changes();
    }

    pub(crate) fn flush_changes(&self) -> bool {
        self.flush_locked(&mut self.inner.lock())
    }

    fn flush_locked(&self, g: &mut ShardState) -> bool {
        // A migration can remove the last row. Leaving the old file on disk
        // would bring it back the next time this bucket gets a new torrent.
        if g.savechanges && jsonstream::try_write_gz_json(&path_db(&self.key), &g.db).is_ok() {
            g.savechanges = false;
            note_stats_change(&self.key);
        }
        !g.savechanges
    }

    /// A concurrent parser may refill a bucket during a migration. Check it
    /// and persist any removal before withdrawing the key, under one lock.
    pub fn unregister_if_empty(&self) -> bool {
        let mut state = self.inner.lock();
        if !state.db.is_empty() || !MASTER_DB.contains_key(&self.key) {
            return false;
        }
        if !self.flush_locked(&mut state) {
            log::warn(
                cat::FDB,
                "Keeping index entry after an empty shard write failed",
            );
            return false;
        }
        remove_key_from_master_db(&self.key);
        true
    }

    /// Force a write even for a clean shard. A failed write stays dirty for a retry.
    pub fn save_now(&self) -> bool {
        let mut g = self.inner.lock();
        g.savechanges = jsonstream::try_write_gz_json(&path_db(&self.key), &g.db).is_err();
        if !g.savechanges {
            note_stats_change(&self.key);
        }
        !g.savechanges
    }

    /// A migration stages its row outside the source lock. Put it back if the
    /// destination could not be opened, so the next pass can retry safely.
    pub fn migrate_or_restore(&self, row: TorrentDetails, new_key: &str) -> bool {
        duplicates::with_reactivations(|keys| self.migrate_with(row, new_key, keys))
    }

    fn migrate_with(&self, row: TorrentDetails, new_key: &str, keys: &mut Vec<String>) -> bool {
        if migrate_to(&row, new_key, keys) {
            return true;
        }
        self.modify(|rows| {
            rows.entry(row.url.clone()).or_insert(row);
            true
        });
        false
    }

    pub fn add_or_update(&self, torrent: &TorrentDetails) {
        self.upsert(torrent, None);
    }

    pub(crate) fn upsert(&self, torrent: &TorrentDetails, merge: Option<MergeExisting>) -> bool {
        duplicates::with_reactivations(|keys| self.upsert_with(torrent, merge, keys))
    }

    fn upsert_with(
        &self,
        torrent: &TorrentDetails,
        merge: Option<MergeExisting>,
        reactivated: &mut Vec<String>,
    ) -> bool {
        let id = torrent_id_from_url(&torrent.trackerName, &torrent.url);
        let _guard = id_index::write_guard(id);
        let mut migrate: Option<(TorrentDetails, String, bool)> = None;
        // Read before taking this shard's lock: the copy a changed name leaves behind in
        // another bucket tells a replaced torrent from a new topic.
        let moved_from = id_index::lookup(&torrent.trackerName, id)
            .filter(|k| k.as_ref() != self.key)
            .and_then(|k| {
                open_read(&k, false, false)
                    .into_iter()
                    .find(|(url, row)| {
                        row.trackerName.eq_ignore_ascii_case(&torrent.trackerName)
                            && torrent_id_from_url(&torrent.trackerName, url) == id
                    })
                    .map(|(_, row)| row)
            });
        {
            let mut state = self.inner.lock();
            // An unlisted file can still contain unrelated rows from a
            // previous migration. Commit it before publishing any of them.
            let backup =
                (!state.db.is_empty() && !MASTER_DB.contains_key(&self.key)).then(|| state.clone());
            let Some(updated) = add_or_update_core(
                &self.key,
                &mut state,
                torrent,
                &mut migrate,
                merge,
                moved_from.as_ref(),
            ) else {
                return false;
            };
            if migrate.is_none() {
                if let Some(previous) = backup {
                    if let Err(error) =
                        jsonstream::try_write_gz_json(&path_db(&self.key), &state.db)
                    {
                        *state = previous;
                        log::warn(cat::FDB, format!("Could not reactivate shard: {error}"));
                        return false;
                    }
                    state.savechanges = false;
                    // A client may have synced past the imported row's date.
                    // Keep the original timestamps for duplicate selection.
                    set_shard(&self.key, updated.max(time::now()));
                    note_stats_change(&self.key);
                    reactivated.push(self.key.clone());
                } else {
                    add_or_update_master_db(&self.key, updated);
                }
            }
        }
        let mut final_key = self.key.clone();
        if let Some((t, new_key, now_empty)) = migrate {
            if !self.migrate_with(t, &new_key, reactivated) {
                return false;
            }
            if now_empty {
                self.unregister_if_empty();
            }
            final_key = new_key;
        }
        // The same torrent (tracker + numeric id) may already sit in another bucket under an
        // older name: the newest row wins, the old copy goes (outside this shard's lock).
        let previous =
            id_index::lookup(&torrent.trackerName, id).filter(|k| k.as_ref() != final_key);
        // Commit before deleting the old copy or acknowledging a partial feed row.
        if final_key == self.key && (previous.is_some() || merge.is_some()) && !self.flush_changes()
        {
            return false;
        }
        if let Some(previous) = previous {
            remove_by_id(&previous, &torrent.trackerName, id);
        }
        id_index::record(&torrent.trackerName, id, &final_key);
        true
    }
}

/// Remove a copy only after the remaining rows are committed, including an
/// empty shard. Keep the original order and sync cursor on a failed write.
fn remove_from_shard(key: &str, select: impl Fn(&str, &TorrentDetails) -> bool) -> usize {
    if key.is_empty() || !MASTER_DB.contains_key(key) {
        return 0;
    }
    let Some(shard) = open_write(key) else {
        return 0;
    };
    let mut state = shard.inner.lock();
    if !MASTER_DB.contains_key(key) {
        return 0;
    }
    // Keep bulk pruning linear, including when a sync removes an entire
    // bucket. Original positions are needed only to roll back a failed write.
    let mut positions = Vec::new();
    let mut index = 0;
    let removed: Vec<_> = state
        .db
        .extract_if(.., |url, row| {
            let remove = select(url, row);
            if remove {
                positions.push(index);
            }
            index += 1;
            remove
        })
        .collect();
    if removed.is_empty() {
        return 0;
    }

    if let Err(error) = jsonstream::try_write_gz_json(&path_db(key), &state.db) {
        for (index, (url, row)) in positions.into_iter().zip(removed) {
            state.db.shift_insert(index, url, row);
        }
        log::warn(cat::FDB, format!("Could not persist row removal: {error}"));
        return 0;
    }
    state.savechanges = false;
    if state.db.is_empty() {
        remove_key_from_master_db(key);
    } else {
        note_stats_change(key);
        set_shard(key, time::now());
    }
    removed.len()
}

/// Drop the given URLs and update the shard timestamp for sync clients.
pub fn remove_urls(key: &str, urls: &[String]) -> usize {
    if urls.is_empty() {
        return 0;
    }
    let urls: HashSet<_> = urls.iter().map(String::as_str).collect();
    remove_from_shard(key, |url, _| urls.contains(url))
}

/// Drop every row of `tracker` with torrent ID `id` after a move to another bucket.
pub fn remove_by_id(key: &str, tracker: &str, id: i32) -> usize {
    let _guard = id_index::write_guard(id);
    remove_from_shard(key, |url, row| {
        row.trackerName.eq_ignore_ascii_case(tracker) && torrent_id_from_url(tracker, url) == id
    })
}

fn upt(
    t: &mut TorrentDetails,
    st: &mut ShardState,
    update_full: &mut bool,
    uptfull: bool,
    updatetime: bool,
) {
    st.savechanges = true;
    if updatetime {
        t.updateTime = time::now();
        t.ffprobe_tryingdata = 0;
    }
    if uptfull {
        *update_full = true;
    }
}

fn is_lostfilm(t: &str) -> bool {
    t.eq_ignore_ascii_case("lostfilm")
}

fn drop_bare_lostfilm(st: &mut ShardState, t: &TorrentDetails) {
    if is_lostfilm(&t.trackerName) {
        if let Some(i) = t.url.find('#') {
            let bare = &t.url[..i];
            if !bare.is_empty() && st.db.shift_remove(bare).is_some() {
                st.savechanges = true;
            }
        }
    }
}

fn find_by_id<'a>(
    db: &'a ShardMap,
    torrent: &TorrentDetails,
) -> Option<(&'a String, &'a TorrentDetails)> {
    let id = torrent_id_from_url(&torrent.trackerName, &torrent.url);
    if id <= 0 {
        return None;
    }
    db.iter().find(|(url, row)| {
        row.trackerName.eq_ignore_ascii_case(&torrent.trackerName)
            && torrent_id_from_url(&torrent.trackerName, url) == id
    })
}

fn add_or_update_core(
    fdbkey: &str,
    st: &mut ShardState,
    torrent: &TorrentDetails,
    migrate: &mut Option<(TorrentDetails, String, bool)>,
    merge: Option<MergeExisting>,
    moved_from: Option<&TorrentDetails>,
) -> Option<DateTime<Utc>> {
    let mut found_by_id = false;
    let mut existing: Option<TorrentDetails> = st.db.get(&torrent.url).cloned();

    if existing.is_none() {
        let hit = find_by_id(&st.db, torrent).map(|(url, _)| url.clone());
        if let Some(k) = hit {
            if let Some(mut t) = st.db.shift_remove(&k) {
                t.url = torrent.url.clone();
                existing = Some(t);
                found_by_id = true;
            }
        }
    }

    let c = conf();
    let updated;

    if let Some(mut t) = existing {
        let mut merged;
        let torrent = if let Some(merge) = merge {
            merged = torrent.clone();
            merge(&mut merged, &t);
            &merged
        } else {
            torrent
        };
        let mut update_full = false;
        if found_by_id {
            // The url changed (new slug or domain). Sync clients only get a full row when
            // updateTime is newer than their cursor - a silent url change would reach them slim
            // and could not be created there.
            upt(&mut t, st, &mut update_full, false, true);
        }

        // types
        if !torrent.types.is_empty() {
            if t.types.is_empty() {
                t.types = torrent.types.clone();
                upt(&mut t, st, &mut update_full, true, true);
            } else {
                let added = torrent
                    .types
                    .iter()
                    .any(|ty| !ty.is_empty() && !t.types.contains(ty));
                if added {
                    upt(&mut t, st, &mut update_full, true, true);
                }
                t.types = torrent.types.clone();
            }
        }

        if torrent.trackerName != t.trackerName {
            t.trackerName = torrent.trackerName.clone();
            upt(&mut t, st, &mut update_full, true, true);
        }

        if torrent.title != t.title {
            t.title = torrent.title.clone();
            upt(&mut t, st, &mut update_full, true, true);
        }

        let mut rehashed = false;
        if !is_blank(&torrent.magnet) && torrent.magnet != t.magnet {
            let old = magnet_xt_hash(&t.magnet);
            let changed = old != magnet_xt_hash(&torrent.magnet);
            rehashed = old.is_some() && changed;
            if rehashed {
                first_seen::preserve(&t);
            }
            // An Atom or RSS replacement invalidates the old size even when
            // the new feed entry supplies no size of its own.
            if (t.trackerName.eq_ignore_ascii_case("rutracker")
                || (merge.is_some() && t.trackerName.eq_ignore_ascii_case("kinozal")))
                && is_blank(&torrent.sizeName)
                && changed
            {
                t.sizeName.clear();
                t.size = 0.0;
            }
            t.ffprobe_tryingdata = 0;
            t.ffprobe = None;
            t.magnet = torrent.magnet.clone();
            upt(&mut t, st, &mut update_full, false, true);
        }

        // Keep the previous topic date until the previous hash has been captured.
        let redated = !time::is_min(&torrent.createTime) && torrent.createTime > t.createTime;
        if redated {
            t.createTime = torrent.createTime;
            upt(&mut t, st, &mut update_full, false, false);
        }

        if rehashed || time::is_min(&t.firstSeen) {
            let change = if rehashed {
                first_seen::Change::Replacement { redated }
            } else {
                first_seen::Change::Existing
            };
            let before = t.first_seen_or_created();
            let pending = t.firstSeenPending.is_some();
            if first_seen::stamp(fdbkey, &mut t, torrent, change) {
                st.savechanges = true;
                // Both the shard and the row must pass the incremental sync cursor.
                // Filling an identical legacy date need not resync the whole database.
                if pending || before.timestamp() != t.first_seen_or_created().timestamp() {
                    t.updateTime = time::now();
                }
            }
        }

        if torrent.sid != t.sid {
            if t.sid == 0 && torrent.sid >= 2 && t.ffprobe_tryingdata >= c.tracksatempt {
                t.ffprobe_tryingdata = 0;
            }
            t.sid = torrent.sid;
            upt(&mut t, st, &mut update_full, false, false);
        }

        if torrent.pir != t.pir {
            t.pir = torrent.pir;
            upt(&mut t, st, &mut update_full, false, false);
        }

        if !is_blank(&torrent.sizeName) && torrent.sizeName != t.sizeName {
            t.sizeName = torrent.sizeName.clone();
            upt(&mut t, st, &mut update_full, true, true);
        }

        if !is_blank(&torrent.name) && torrent.name != t.name {
            t.name = torrent.name.clone();
            t._sn = search_name_or_empty(&t.name);
            upt(&mut t, st, &mut update_full, false, true);
        } else if is_blank(&t.name) && !is_blank(&torrent.title) {
            t.name = torrent.title.clone();
            t._sn = search_name_or_empty(&t.name);
            upt(&mut t, st, &mut update_full, false, true);
        }
        if is_blank(&t._sn) {
            if !is_blank(&t.name) {
                t._sn = search_name_or_empty(&t.name);
            } else if !is_blank(&torrent.title) {
                t._sn = search_name_or_empty(&torrent.title);
            }
            if !is_blank(&t._sn) {
                upt(&mut t, st, &mut update_full, false, true);
            }
        }

        if !is_blank(&torrent.originalname) && torrent.originalname != t.originalname {
            t.originalname = torrent.originalname.clone();
            t._so = search_name_or_empty(&t.originalname);
            upt(&mut t, st, &mut update_full, false, true);
        } else if is_blank(&t.originalname) {
            t.originalname = if !is_blank(&t.name) {
                t.name.clone()
            } else {
                torrent.title.clone()
            };
            t._so = search_name_or_empty(&t.originalname);
            upt(&mut t, st, &mut update_full, false, true);
        }
        if is_blank(&t._so) {
            if !is_blank(&t.originalname) {
                t._so = search_name_or_empty(&t.originalname);
            } else if !is_blank(&t.name) {
                t._so = search_name_or_empty(&t.name);
            } else if !is_blank(&torrent.title) {
                t._so = search_name_or_empty(&torrent.title);
            }
            if !is_blank(&t._so) {
                upt(&mut t, st, &mut update_full, false, true);
            }
        }

        if torrent.relased > 0 && torrent.relased != t.relased {
            t.relased = torrent.relased;
            upt(&mut t, st, &mut update_full, false, true);
        }

        if torrent.ffprobe.is_some() && t.ffprobe.is_none() {
            t.ffprobe = torrent.ffprobe.clone();
            upt(&mut t, st, &mut update_full, false, true);
        }

        if update_full {
            update_full_details(&mut t);
        }
        if c.logFdb {
            append_fdb_log(torrent, &t);
        }

        t.checkTime = time::now();
        updated = t.updateTime;

        drop_bare_lostfilm(st, &t);

        if is_lostfilm(&t.trackerName) {
            let new_key = key_db(&t.name, &t.originalname);
            if !new_key.is_empty()
                && new_key != fdbkey
                && new_key.find(':').map(|i| i > 0).unwrap_or(false)
            {
                st.db.shift_remove(&t.url);
                st.savechanges = true;
                let now_empty = st.db.is_empty();
                *migrate = Some((t, new_key, now_empty));
                return Some(updated);
            }
        }

        if found_by_id {
            st.db.entry(t.url.clone()).or_insert(t);
        } else {
            st.db.insert(t.url.clone(), t);
        }
    } else {
        if is_blank(&torrent.magnet) || torrent.types.is_empty() {
            // A rejected destination cannot replace the indexed source row.
            return None;
        }

        let mut name = if !torrent.name.is_empty() {
            torrent.name.clone()
        } else {
            torrent.title.clone()
        };
        let mut originalname = if !torrent.originalname.is_empty() {
            torrent.originalname.clone()
        } else {
            name.clone()
        };
        if is_blank(&name) && !is_blank(&torrent.title) {
            name = torrent.title.clone();
        }
        if is_blank(&originalname) {
            originalname = if !name.is_empty() {
                name.clone()
            } else {
                torrent.title.clone()
            };
        }

        let mut t = TorrentDetails {
            url: torrent.url.clone(),
            types: torrent.types.clone(),
            trackerName: torrent.trackerName.clone(),
            createTime: torrent.createTime,
            updateTime: torrent.updateTime,
            title: torrent.title.clone(),
            name,
            originalname,
            pir: torrent.pir,
            sid: torrent.sid,
            relased: torrent.relased,
            sizeName: torrent.sizeName.clone(),
            magnet: torrent.magnet.clone(),
            ffprobe: torrent.ffprobe.clone(),
            ..Default::default()
        };

        if let Some(old) = moved_from {
            first_seen::preserve(old);
        }
        first_seen::stamp(
            fdbkey,
            &mut t,
            torrent,
            first_seen::Change::Insert(moved_from),
        );

        t._sn = search_name_or_empty(&t.name);
        if is_blank(&t._sn) && !is_blank(&t.title) {
            t._sn = search_name_or_empty(&t.title);
        }
        t._so = search_name_or_empty(&t.originalname);
        if is_blank(&t._so) {
            if !is_blank(&t.name) {
                t._so = search_name_or_empty(&t.name);
            } else if !is_blank(&t.title) {
                t._so = search_name_or_empty(&t.title);
            }
        }

        st.savechanges = true;
        update_full_details(&mut t);

        if c.logFdb {
            append_fdb_log(torrent, &t);
        }

        drop_bare_lostfilm(st, &t);
        updated = t.updateTime;
        st.db.entry(t.url.clone()).or_insert(t);
    }
    Some(updated)
}

// ---------------------------------------------------------------------------
// Open read / write
// ---------------------------------------------------------------------------

/// Write handle; dropping it saves the shard (if dirty) and releases the refcount.
pub struct WriteGuard {
    db: Arc<FileDb>,
}

impl std::ops::Deref for WriteGuard {
    type Target = FileDb;
    fn deref(&self) -> &FileDb {
        &self.db
    }
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        self.db.save_changes_if_needed();
        let key = self.db.key.clone();
        let mut remove = false;
        if let Some(val) = OPEN_WRITE_TASK.get(&key) {
            if Arc::ptr_eq(&val.db, &self.db) {
                let mut remaining = val.openconnection.fetch_sub(1, Ordering::SeqCst) - 1;
                if remaining < 0 {
                    val.openconnection.store(0, Ordering::SeqCst);
                    remaining = 0;
                    log::warn(cat::FDB, format!("openconnection underflow for key={key}"));
                }
                if remaining <= 0 {
                    let c = conf();
                    if !c.evercache.enable || c.evercache.validHour > 0 {
                        remove = true;
                    }
                }
            }
        }
        if remove {
            OPEN_WRITE_TASK.remove_if(&key, |_, v| {
                Arc::ptr_eq(&v.db, &self.db) && v.openconnection.load(Ordering::SeqCst) <= 0
            });
        }
    }
}

/// Snapshot of a shard.
pub fn open_read(key: &str, update_lastread: bool, cache: bool) -> ShardMap {
    if let Some(val) = OPEN_WRITE_TASK.get(key) {
        if update_lastread {
            val.countread.fetch_add(1, Ordering::Relaxed);
            *val.lastread.lock() = time::now();
        }
        return val.db.snapshot();
    }

    let Some(shard) = FileDb::load(key) else {
        // Keep legacy partial reads available without caching an incomplete writable shard.
        return read_shard(&path_db(key)).unwrap_or_default();
    };
    let fdb = Arc::new(shard);
    let c = conf();
    if c.evercache.enable && (cache || c.evercache.validHour == 0) {
        let wtm = Arc::new(WriteTask {
            db: fdb.clone(),
            lastread: Mutex::new(if update_lastread {
                time::now()
            } else {
                time::min()
            }),
            create: time::now(),
            countread: AtomicI32::new(if update_lastread { 1 } else { 0 }),
            openconnection: AtomicI32::new(0),
        });
        let entry = OPEN_WRITE_TASK.entry(key.to_string()).or_insert(wtm);
        return entry.db.snapshot();
    }
    fdb.snapshot()
}

/// Drop every row of shard `key` for which `keep` is false; returns how many were removed.
/// A shard left empty is unregistered from masterDb.
pub fn retain_rows(key: &str, keep: impl Fn(&TorrentDetails) -> bool) -> usize {
    remove_from_shard(key, |_, row| !keep(row))
}

/// Write handle to a shard (shared, refcounted).
pub fn open_write(key: &str) -> Option<WriteGuard> {
    loop {
        if let Some(existing) = OPEN_WRITE_TASK.get(key).map(|e| e.clone()) {
            existing.openconnection.fetch_add(1, Ordering::SeqCst);
            if let Some(again) = OPEN_WRITE_TASK.get(key) {
                if Arc::ptr_eq(&again, &existing) {
                    return Some(WriteGuard {
                        db: existing.db.clone(),
                    });
                }
            }
            let left = existing.openconnection.fetch_sub(1, Ordering::SeqCst) - 1;
            if left < 0 {
                existing.openconnection.store(0, Ordering::SeqCst);
            }
            continue;
        }

        let fdb = Arc::new(FileDb::load(key)?);
        let wtm = Arc::new(WriteTask {
            db: fdb.clone(),
            lastread: Mutex::new(time::min()),
            create: time::now(),
            countread: AtomicI32::new(0),
            openconnection: AtomicI32::new(1),
        });
        match OPEN_WRITE_TASK.entry(key.to_string()) {
            dashmap::mapref::entry::Entry::Vacant(v) => {
                v.insert(wtm);
                return Some(WriteGuard { db: fdb });
            }
            dashmap::mapref::entry::Entry::Occupied(_) => continue,
        }
    }
}

/// Move a row into another bucket (after name/originalname change).
pub fn migrate_torrent_to_new_key(t: &TorrentDetails, new_key: &str) -> bool {
    duplicates::with_reactivations(|keys| migrate_to(t, new_key, keys))
}

fn migrate_to(t: &TorrentDetails, new_key: &str, keys: &mut Vec<String>) -> bool {
    let Some(w) = open_write(new_key) else {
        return false;
    };
    w.upsert_with(t, None, keys) && w.flush_changes()
}

/// Group by bucket key and upsert.
pub fn add_or_update<T: AsRef<TorrentDetails>>(torrents: &[T]) {
    add_or_update_counted(torrents);
}

/// Count only accepted rows in successfully persisted shards, as in [`upsert_counted`].
pub fn add_or_update_counted<T: AsRef<TorrentDetails>>(torrents: &[T]) -> usize {
    let mut groups: IndexMap<String, Vec<&TorrentDetails>> = IndexMap::new();
    for t in torrents {
        let t = t.as_ref();
        groups
            .entry(key_db(&t.name, &t.originalname))
            .or_default()
            .push(t);
    }
    let mut saved = 0;
    for (key, list) in groups {
        let Some(w) = open_write(&key) else {
            continue;
        };
        let mut accepted = 0;
        for t in list {
            if w.upsert(t, None) {
                accepted += 1;
            }
        }
        if w.flush_changes() {
            saved += accepted;
        }
    }
    saved
}

type MergeExisting = fn(&mut TorrentDetails, &TorrentDetails);

/// Upsert a partial listing. Preserve fields the source omits, including when a
/// changed title moves a known topic to another bucket.
pub fn upsert_partial(torrent: TorrentDetails, merge: MergeExisting) -> bool {
    upsert_partial_with(torrent, merge, |_| ()).is_some()
}

/// Inspect the merged row after a successful write, while its shard is still open.
pub fn upsert_partial_with<R>(
    mut torrent: TorrentDetails,
    merge: MergeExisting,
    inspect: impl FnOnce(&TorrentDetails) -> R,
) -> Option<R> {
    let key = key_db(&torrent.name, &torrent.originalname);
    let id = torrent_id_from_url(&torrent.trackerName, &torrent.url);
    duplicates::with_reactivations(|keys| {
        let _guard = id_index::write_guard(id);
        if let Some(previous) = id_index::lookup(&torrent.trackerName, id).filter(|k| **k != key) {
            let shard = open_write(&previous)?;
            if let Some(stored) = shard.with_db(|rows| by_url_or_id(rows, &torrent)) {
                merge(&mut torrent, &stored);
            }
        }
        let shard = open_write(&key)?;
        if !shard.upsert_with(&torrent, Some(merge), keys) {
            return None;
        }
        shard.with_db(|rows| rows.get(&torrent.url).map(inspect))
    })
}

/// Upsert where each row goes through an async step that owns it: the step sees the
/// stored row (found by `lookup`, usually [`by_url`]), may download a .torrent / fill
/// the magnet across `.await`s, and returns `Some(row)` to save or `None` to skip.
pub async fn add_or_update_async<T, L, F, Fut>(torrents: Vec<T>, lookup: L, step: F)
where
    T: AsRef<TorrentDetails>,
    L: Fn(&ShardMap, &T) -> Option<TorrentDetails>,
    F: FnMut(T, Option<TorrentDetails>) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    upsert_counted(torrents, lookup, step).await;
}

/// Return the number of accepted rows whose shard was successfully persisted.
pub async fn upsert_counted<T, L, F, Fut>(torrents: Vec<T>, lookup: L, mut step: F) -> usize
where
    T: AsRef<TorrentDetails>,
    L: Fn(&ShardMap, &T) -> Option<TorrentDetails>,
    F: FnMut(T, Option<TorrentDetails>) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let mut groups: IndexMap<String, Vec<T>> = IndexMap::new();
    for t in torrents {
        let key = {
            let r = t.as_ref();
            key_db(&r.name, &r.originalname)
        };
        groups.entry(key).or_default().push(t);
    }
    let mut saved = 0;
    for (key, list) in groups {
        let Some(w) = open_write(&key) else {
            continue;
        };
        let mut accepted = 0;
        for t in list {
            let cached = w.with_db(|db| lookup(db, &t));
            if let Some(t) = step(t, cached).await {
                if w.upsert(t.as_ref(), None) {
                    accepted += 1;
                }
            }
        }
        if w.flush_changes() {
            saved += accepted;
        }
    }
    saved
}

/// Default lookup for [`add_or_update_async`]: stored row with the same url.
pub fn by_url<T: AsRef<TorrentDetails>>(db: &ShardMap, t: &T) -> Option<TorrentDetails> {
    db.get(&t.as_ref().url).cloned()
}

/// Match the same row the write will update, including after a domain change.
/// The caller still checks whether this revision's magnet can be reused.
pub fn by_url_or_id<T: AsRef<TorrentDetails>>(db: &ShardMap, t: &T) -> Option<TorrentDetails> {
    let torrent = t.as_ref();
    db.get(&torrent.url)
        .filter(|row| row.trackerName.eq_ignore_ascii_case(&torrent.trackerName))
        .or_else(|| find_by_id(db, torrent).map(|(_, row)| row))
        .cloned()
}

/// Update ffprobe attempt counter / streams for a torrent found by magnet.
pub fn update_torrent_ffprobe_info(
    torrent_key: &str,
    magnet: &str,
    ffprobe_trying_data: i32,
    streams: Option<Vec<crate::models::FfStream>>,
) {
    if torrent_key.is_empty() || magnet.is_empty() {
        return;
    }
    let Some(w) = open_write(torrent_key) else {
        return;
    };
    w.modify(|db| {
        if !MASTER_DB.contains_key(torrent_key) {
            return false;
        }
        let Some(t) = db
            .values_mut()
            .find(|t| !t.magnet.is_empty() && t.magnet.eq_ignore_ascii_case(magnet))
        else {
            return false;
        };
        let mut updated = false;
        if t.ffprobe_tryingdata != ffprobe_trying_data {
            t.ffprobe_tryingdata = ffprobe_trying_data;
            updated = true;
        }
        if let Some(s) = streams.as_ref().filter(|s| !s.is_empty()) {
            t.ffprobe = Some(s.clone());
            updated = true;
        }
        if updated {
            t.updateTime = time::now();
            add_or_update_master_db(torrent_key, t.updateTime);
        }
        updated
    });
}

// ---------------------------------------------------------------------------
// fdb.YYYY-MM-DD.log
// ---------------------------------------------------------------------------

const FDB_LOG_DIR: &str = "Data/log";
const FDB_LOG_PREFIX: &str = "fdb.";

fn fdb_log_files() -> Vec<(std::path::PathBuf, u64, chrono::NaiveDate)> {
    let mut list = Vec::new();
    if let Ok(rd) = std::fs::read_dir(FDB_LOG_DIR) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(stem) = name
                .strip_prefix(FDB_LOG_PREFIX)
                .and_then(|s| s.strip_suffix(".log"))
            else {
                continue;
            };
            if let Ok(d) = chrono::NaiveDate::parse_from_str(stem, "%Y-%m-%d") {
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                list.push((e.path(), len, d));
            }
        }
    }
    list
}

/// Unix seconds of the last retention / size cleanup (at most once a minute, not per line).
static FDB_LOG_CLEANUP_AT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
const FDB_LOG_CLEANUP_EVERY_SECS: i64 = 60;

fn append_fdb_log(torrent: &TorrentDetails, t: &TorrentDetails) {
    use std::io::Write;
    let c = conf();
    let _ = std::fs::create_dir_all(FDB_LOG_DIR);
    let path = format!(
        "{FDB_LOG_DIR}/{FDB_LOG_PREFIX}{}.log",
        Utc::now().format("%Y-%m-%d")
    );
    if let Ok(line) = serde_json::to_string(&[torrent, t]) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }
    let now = Utc::now().timestamp();
    let last = FDB_LOG_CLEANUP_AT.load(std::sync::atomic::Ordering::Relaxed);
    if now - last >= FDB_LOG_CLEANUP_EVERY_SECS
        && FDB_LOG_CLEANUP_AT
            .compare_exchange(
                last,
                now,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    {
        cleanup_fdb_logs(c.logFdbRetentionDays, c.logFdbMaxSizeMb, c.logFdbMaxFiles);
    }
}

/// Retention by age, then size / count limits (oldest files first).
pub fn cleanup_fdb_logs(retention_days: i32, max_size_mb: i32, max_files: i32) {
    if retention_days > 0 {
        let cutoff = Utc::now().date_naive() - chrono::Duration::days(retention_days as i64);
        for (p, _, d) in fdb_log_files() {
            if d < cutoff {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    purge_fdb_log(max_size_mb, max_files);
}

/// FileDB change journals on disk: (files, total bytes, oldest day, newest day).
pub fn fdb_log_usage() -> (
    usize,
    u64,
    Option<chrono::NaiveDate>,
    Option<chrono::NaiveDate>,
) {
    let list = fdb_log_files();
    let total = list.iter().map(|x| x.1).sum();
    let oldest = list.iter().map(|x| x.2).min();
    let newest = list.iter().map(|x| x.2).max();
    (list.len(), total, oldest, newest)
}

/// Delete all FileDB change journals; returns (files removed, bytes freed).
pub fn clear_fdb_logs() -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0;
    for (p, len, _) in fdb_log_files() {
        if std::fs::remove_file(p).is_ok() {
            n += 1;
            bytes += len;
        }
    }
    (n, bytes)
}

fn purge_fdb_log(max_size_mb: i32, max_files: i32) {
    if max_size_mb <= 0 && max_files <= 0 {
        return;
    }
    let max_bytes = if max_size_mb > 0 {
        max_size_mb as u64 * 1024 * 1024
    } else {
        u64::MAX
    };
    let max_files = if max_files > 0 {
        max_files as usize
    } else {
        usize::MAX
    };
    let mut list = fdb_log_files();
    list.sort_by_key(|x| x.2);
    let mut total: u64 = list.iter().map(|x| x.1).sum();
    let mut count = list.len();
    for (p, len, _) in list {
        if total <= max_bytes && count <= max_files {
            break;
        }
        if std::fs::remove_file(p).is_ok() {
            total = total.saturating_sub(len);
            count -= 1;
        }
    }
}

/// Number of cached open shards (diagnostics).
pub fn open_write_task_count() -> usize {
    OPEN_WRITE_TASK.len()
}

/// Search helper: `search_name` re-export for callers building keys.
#[cfg(test)]
mod tests {
    #[test]
    fn cached_torrent_survives_a_host_change_but_ids_are_scoped_to_the_tracker() {
        let mut row = super::TorrentDetails {
            trackerName: "rutracker".into(),
            url: "https://old.example/forum/viewtopic.php?t=42".into(),
            ..Default::default()
        };
        let mut db = super::ShardMap::new();
        db.insert(row.url.clone(), row.clone());
        row.url = "https://new.example/forum/viewtopic.php?t=42".into();
        assert!(super::by_url_or_id(&db, &row).is_some());
        row.trackerName = "nnmclub".into();
        assert!(super::by_url_or_id(&db, &row).is_none());
        row.trackerName = "rutracker".into();
        row.url.push('1');
        assert!(super::by_url_or_id(&db, &row).is_none());
    }

    #[test]
    fn shard_with_null_row_is_readable() {
        let dir = std::env::temp_dir().join(format!("crab-shard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s").to_string_lossy().to_string();
        let v = serde_json::json!({"a": null, "b": {"url": "b", "title": "T"}, "c": 5});
        super::write_gz_json(&p, &v);
        let m = super::read_shard(&p).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m["b"].title, "T");
        let _ = std::fs::remove_dir_all(dir);
    }
}

pub fn sn(s: &str) -> Option<String> {
    search_name(s)
}
