// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! masterDb: bucket key → last update time; persisted to `Data/masterDb.bz` with daily backups.

use chrono::{DateTime, Duration, Utc};
use dashmap::DashMap;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::{jsonstream::*, OPEN_WRITE_TASK};
use crate::log::{self, cat};
use crate::models::MasterDbShard;
use crate::{conf, time};

/// Global masterDb. Loaded lazily on first access.
pub static MASTER_DB: Lazy<DashMap<String, MasterDbShard>> = Lazy::new(load_master_db);

static DIRTY: AtomicBool = AtomicBool::new(false);
static PERSIST_LOCK: Mutex<()> = parking_lot::const_mutex(());

// Offline maintenance uses the same lazy index. Loading it must not change
// the sync checkpoint or convert a legacy file during a read-only report.
enum StartupAction {
    ConvertLegacy,
    ResetSync,
}

static STARTUP_ACTION: Mutex<Option<StartupAction>> = parking_lot::const_mutex(None);

fn mark_dirty() {
    DIRTY.store(true, Ordering::SeqCst);
}

fn dated_name(days_back: i64) -> String {
    let d = chrono::Local::now().date_naive() - Duration::days(days_back);
    format!("Data/masterDb_{}.bz", d.format("%d-%m-%Y"))
}

fn load_master_db() -> DashMap<String, MasterDbShard> {
    let main = "Data/masterDb.bz";
    if std::path::Path::new(main).exists() {
        if let Some(m) = read_gz_json::<HashMap<String, MasterDbShard>>(main) {
            return m.into_iter().collect();
        }
    }
    for back in [0, 1] {
        let p = dated_name(back);
        if std::path::Path::new(&p).exists() {
            if let Some(m) = read_gz_json::<HashMap<String, MasterDbShard>>(&p) {
                return m.into_iter().collect();
            }
        }
    }
    // legacy format (before 29.08.2023): key → DateTime
    if std::path::Path::new(main).exists() {
        if let Some(old) = read_gz_json::<HashMap<String, serde_json::Value>>(main) {
            let map: DashMap<String, MasterDbShard> = DashMap::new();
            for (k, v) in old {
                if let Some(dt) = v.as_str().and_then(time::parse_net) {
                    map.insert(
                        k,
                        MasterDbShard {
                            updateTime: dt,
                            fileTime: time::to_file_time_utc(&dt),
                        },
                    );
                }
            }
            if !map.is_empty() {
                *STARTUP_ACTION.lock() = Some(StartupAction::ConvertLegacy);
                return map;
            }
        }
    }
    *STARTUP_ACTION.lock() = Some(StartupAction::ResetSync);
    DashMap::new()
}

/// Apply server-only startup actions once, before serving requests.
pub fn init_master_db() -> usize {
    let count = MASTER_DB.len();
    let action = STARTUP_ACTION.lock().take();
    match action {
        Some(StartupAction::ConvertLegacy) => {
            write_gz_json("Data/masterDb.bz", &snapshot_for_disk());
        }
        Some(StartupAction::ResetSync) => {
            let _ = std::fs::remove_file("Data/temp/lastsync.txt");
        }
        None => {}
    }
    count
}

pub fn master_db() -> &'static DashMap<String, MasterDbShard> {
    &MASTER_DB
}

/// Snapshot of masterDb as Vec (key, shard).
pub fn master_db_snapshot() -> Vec<(String, MasterDbShard)> {
    MASTER_DB
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect()
}

/// The single write point for masterDb entries.
pub fn set_shard(key: &str, update_time: DateTime<Utc>) {
    if key.is_empty() {
        return;
    }
    MASTER_DB.insert(
        key.to_string(),
        MasterDbShard {
            updateTime: update_time,
            fileTime: time::to_file_time_utc(&update_time),
        },
    );
    mark_dirty();
}

/// Insert a shard record verbatim (sync import keeps remote fileTime).
pub fn set_shard_raw(key: &str, shard: MasterDbShard) {
    if key.is_empty() {
        return;
    }
    MASTER_DB.insert(key.to_string(), shard);
    mark_dirty();
}

pub fn remove_key_from_master_db(key: &str) {
    if key.is_empty() {
        return;
    }
    if MASTER_DB.remove(key).is_some() {
        mark_dirty();
        super::note_stats_change(key);
    }
}

pub(crate) fn add_or_update_master_db(key: &str, updated: DateTime<Utc>) {
    if MASTER_DB
        .get(key)
        .is_some_and(|info| updated <= info.updateTime)
    {
        return;
    }
    set_shard(key, updated);
}

/// Persist masterDb + daily backup, drop the 3-days-old backup.
pub fn save_changes_to_file() {
    let _ = persist_master_db(false);
}

fn persist_with(
    dirty: &AtomicBool,
    gate: &Mutex<()>,
    only_if_dirty: bool,
    write: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let _guard = gate.lock();
    if !dirty.swap(false, Ordering::SeqCst) && only_if_dirty {
        return Ok(false);
    }
    if let Err(error) = write() {
        dirty.store(true, Ordering::SeqCst);
        return Err(error);
    }
    Ok(true)
}

fn persist_master_db(only_if_dirty: bool) -> std::io::Result<bool> {
    persist_with(&DIRTY, &PERSIST_LOCK, only_if_dirty, save_snapshot).inspect_err(|error| {
        log::warn(cat::FDB, format!("masterDb persistence failed: {error}"));
    })
}

fn snapshot_for_disk() -> HashMap<String, MasterDbShard> {
    MASTER_DB
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect()
}

fn save_snapshot() -> std::io::Result<()> {
    // fastest gzip level: this file is rewritten every few minutes and read once at start
    write_gz_json_fast("Data/masterDb.bz", &snapshot_for_disk())?;
    let today = dated_name(0);
    if !std::path::Path::new(&today).exists() {
        let _ = std::fs::copy("Data/masterDb.bz", &today);
    }
    let old = dated_name(3);
    if std::path::Path::new(&old).exists() {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

pub fn save_changes_if_dirty() -> bool {
    try_save_changes_if_dirty().unwrap_or(false)
}

/// Distinguish an unchanged index from an attempted write that failed.
pub fn try_save_changes_if_dirty() -> std::io::Result<bool> {
    persist_master_db(true)
}

pub fn is_master_db_dirty() -> bool {
    DIRTY.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// Cron (cache eviction + periodic masterDb persistence)
// ---------------------------------------------------------------------------

fn try_evict_cache_entry(key: &str) -> bool {
    let removed =
        OPEN_WRITE_TASK.remove_if(key, |_, v| v.openconnection.load(Ordering::SeqCst) <= 0);
    if let Some((_, wtm)) = removed {
        wtm.db.save_changes_if_needed();
        return true;
    }
    false
}

fn warn_stuck_open_connections() {
    let now = time::now();
    let stuck: Vec<(String, i32, i64)> = OPEN_WRITE_TASK
        .iter()
        .filter(|e| {
            e.openconnection.load(Ordering::SeqCst) > 0 && now > e.create + Duration::minutes(30)
        })
        .take(5)
        .map(|e| {
            (
                e.key().clone(),
                e.openconnection.load(Ordering::SeqCst),
                (now - e.create).num_minutes(),
            )
        })
        .collect();
    for (k, n, age) in stuck {
        log::warn(
            cat::FDB,
            format!("stuck openconnection={n} key={k} ageMin={age}"),
        );
    }
}

/// Every 10 minutes: persist masterDb when dirty, evict stale cache entries.
pub async fn cron(shutdown: tokio_util::sync::CancellationToken) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(600)) => {}
        }
        if save_changes_if_dirty() {
            log::info(
                cat::FDB,
                format!(
                    "masterDb persisted ({} keys) / {}",
                    MASTER_DB.len(),
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                ),
            );
        }
        let c = conf();
        if !c.evercache.enable || c.evercache.validHour <= 0 {
            continue;
        }
        warn_stuck_open_connections();
        let now = time::now();
        let valid = Duration::hours(c.evercache.validHour as i64);
        let keys: Vec<String> = OPEN_WRITE_TASK
            .iter()
            .filter(|e| now > *e.lastread.lock() + valid)
            .map(|e| e.key().clone())
            .collect();
        let evicted = keys.iter().filter(|k| try_evict_cache_entry(k)).count();
        if evicted > 0 {
            log::warn(
                cat::FDB,
                format!(
                    "evicted {evicted} cache entries (validHour) / {}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                ),
            );
        }
    }
}

/// Every 20 seconds: drop least-read cache entries above maxOpenWriteTask.
pub async fn cron_fast(shutdown: tokio_util::sync::CancellationToken) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(20)) => {}
        }
        let c = conf();
        if !c.evercache.enable || c.evercache.validHour <= 0 {
            continue;
        }
        if OPEN_WRITE_TASK.len() as i32 > c.evercache.maxOpenWriteTask {
            let now = time::now();
            let mut cand: Vec<(String, i32, DateTime<Utc>)> = OPEN_WRITE_TASK
                .iter()
                .filter(|e| now > e.create + Duration::minutes(10))
                .map(|e| {
                    (
                        e.key().clone(),
                        e.countread.load(Ordering::Relaxed),
                        *e.lastread.lock(),
                    )
                })
                .collect();
            cand.sort_by(|a, b| a.1.cmp(&b.1).then(a.2.cmp(&b.2)));
            let dropped = cand
                .iter()
                .take(c.evercache.dropCacheTake.max(0) as usize)
                .filter(|x| try_evict_cache_entry(&x.0))
                .count();
            if dropped > 0 {
                log::warn(
                    cat::FDB,
                    format!(
                        "dropped {dropped} cache entries (maxOpenWriteTask) / {}",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                    ),
                );
            }
        }
    }
}

/// Flush every dirty cached shard + masterDb (shutdown).
pub fn flush_all() {
    let entries: Vec<Arc<super::WriteTask>> =
        OPEN_WRITE_TASK.iter().map(|e| e.value().clone()).collect();
    for e in entries {
        e.db.save_changes_if_needed();
    }
    save_changes_if_dirty();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn changes_during_persistence_remain_dirty() {
        let dirty = AtomicBool::new(true);
        let gate = Mutex::new(());
        assert!(persist_with(&dirty, &gate, true, || {
            dirty.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap());
        assert!(dirty.load(Ordering::SeqCst));
        assert!(persist_with(&dirty, &gate, true, || Ok(())).unwrap());
        assert!(!dirty.load(Ordering::SeqCst));
        assert!(!persist_with(&dirty, &gate, true, || panic!(
            "clean index must not be written"
        ))
        .unwrap());
    }

    #[test]
    fn parallel_saves_take_snapshots_in_write_order() {
        let dirty = AtomicBool::new(true);
        let gate = Mutex::new(());
        let (started_send, started_recv) = mpsc::channel();
        let (release_send, release_recv) = mpsc::channel();
        let snapshots = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let dirty_ref = &dirty;
            let gate_ref = &gate;
            let snapshots_ref = &snapshots;
            let first = scope.spawn(move || {
                persist_with(dirty_ref, gate_ref, false, || {
                    snapshots_ref.lock().push(1);
                    started_send.send(()).unwrap();
                    release_recv.recv().unwrap();
                    Ok(())
                })
                .unwrap()
            });
            started_recv.recv().unwrap();
            let second = scope.spawn(|| {
                persist_with(&dirty, &gate, false, || {
                    snapshots.lock().push(2);
                    Ok(())
                })
                .unwrap()
            });
            assert!(gate.try_lock().is_none());
            release_send.send(()).unwrap();
            assert!(first.join().unwrap());
            assert!(second.join().unwrap());
        });
        assert_eq!(*snapshots.lock(), vec![1, 2]);
    }
}
