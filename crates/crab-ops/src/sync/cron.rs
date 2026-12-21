// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Sync workers pulling `/sync/fdb/torrents` from `syncapi`.
//!
//! * torrents mode: incremental by `fileTime`; checkpoints in `Data/temp/lastsync.txt`
//!   (position of the last imported bucket) and `Data/temp/starsync.txt` (end of the last
//!   complete pass, sent as `start` so older rows come back slim).
//! * spidr mode: full pass of slim rows (sid/pir/url) every `timeSyncSpidr` minutes.
//!
//! While `nextread` is true masterDb + lastsync are saved every `saveCheckpointEveryNBatches`
//! batches or at least every 5 minutes.
//!
//! Unknown slim rows: rows older than `start` come slim (sid/pir/url). When such a url is not
//! in the local bucket the host renamed or moved the row after the client's last full pass and
//! the full row never came (a slim row cannot be created locally). The bucket is then fetched
//! in full through `/sync/fdb?key=…&exact=true` and imported.
//!
//! Deletions: a page carries whole buckets, so for every tracker the host says it serves
//! (`trackers` in `/sync/conf`) the bucket content is authoritative - local rows of such a
//! tracker that the incoming bucket no longer has (removed, merged as duplicates, moved to
//! another bucket by a rename) are dropped after the import.

use anyhow::{anyhow, ensure};
use chrono::{Local, TimeZone};
use crab_core::config::AppOptions;
use crab_core::fdb;
use crab_core::log::{self, cat};
use crab_core::models::{de, TorrentDetails};
use crab_core::trackers::Cancelled;
use crab_core::{conf, time, util};
use indexmap::IndexMap;
use rand::Rng;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use super::client::{self, Client};
use crate::sleep_ct;

const TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";
pub const LAST_SYNC_PATH: &str = "Data/temp/lastsync.txt";
pub const STAR_SYNC_PATH: &str = "Data/temp/starsync.txt";

/// Torrent count reported by the sync host's `/sync/conf` (`-1` = not known yet).
/// Used only for the admin fill-progress display, never for sync logic.
pub static REMOTE_TORRENTS: AtomicI64 = AtomicI64::new(-1);

/// Incoming page (lenient: missing/null collections are distinguishable from empty).
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct RootIn {
    #[serde(deserialize_with = "de::bool")]
    pub nextread: bool,
    #[serde(deserialize_with = "de::i32")]
    pub countread: i32,
    pub collections: Option<Vec<CollectionIn>>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct CollectionIn {
    #[serde(deserialize_with = "de::string")]
    pub Key: String,
    pub Value: Option<ValueIn>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct ValueIn {
    #[serde(deserialize_with = "de::i64")]
    pub fileTime: i64,
    pub torrents: Option<IndexMap<String, TorrentDetails>>,
}

fn now_str() -> String {
    Local::now().format(TIME_FORMAT).to_string()
}

/// Local-time rendering of a file time for logs (`-` for negative).
pub fn format_file_time(file_time: i64) -> String {
    if file_time < 0 {
        return "-".into();
    }
    let dt = time::from_file_time_utc(file_time);
    if time::is_min(&dt) && file_time != 0 {
        return file_time.to_string();
    }
    Local
        .from_utc_datetime(&dt.naive_utc())
        .format(TIME_FORMAT)
        .to_string()
}

/// `hh:mm:ss.t` elapsed format used in sync logs.
pub fn format_elapsed(d: Duration) -> String {
    let total = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{}",
        total / 3600,
        (total / 60) % 60,
        total % 60,
        d.subsec_millis() / 100
    )
}

fn checkpoint_every(c: &AppOptions) -> i32 {
    if c.saveCheckpointEveryNBatches > 0 {
        c.saveCheckpointEveryNBatches
    } else {
        0
    }
}

/// Save by batch count (`every` > 0) or when 5 minutes passed since the last save.
pub fn should_save_checkpoint(every: i32, batch_index: i32, last_save: &mut Instant) -> bool {
    let by_batch = every > 0 && batch_index % every == 0;
    let by_time = last_save.elapsed() > Duration::from_secs(5 * 60);
    if !by_batch && !by_time {
        return false;
    }
    *last_save = Instant::now();
    true
}

/// Rows of a torrents-mode page after `synctrackers` / `syncsport` filters.
pub fn filter_incoming(root: &RootIn, c: &AppOptions) -> (Vec<TorrentDetails>, i32, i32) {
    let mut out = Vec::with_capacity(root.countread.max(0) as usize);
    let (mut by_tracker, mut by_sport) = (0, 0);
    for col in root.collections.iter().flatten() {
        let Some(torrents) = col.Value.as_ref().and_then(|v| v.torrents.as_ref()) else {
            continue;
        };
        for t in torrents.values() {
            if let Some(st) = &c.synctrackers {
                if !t.trackerName.is_empty() && !st.iter().any(|x| x == &t.trackerName) {
                    by_tracker += 1;
                    continue;
                }
            }
            if !c.syncsport && t.types.iter().any(|x| x == "sport") {
                by_sport += 1;
                continue;
            }
            out.push(t.clone());
        }
    }
    (out, by_tracker, by_sport)
}

fn read_checkpoint(path: &str) -> anyhow::Result<i64> {
    let s = std::fs::read_to_string(path)?;
    let t = s.trim_start_matches('\u{feff}').trim();
    t.parse::<i64>()
        .map_err(|_| anyhow!("The input string '{t}' was not in a correct format."))
}

fn write_checkpoint(path: &str, v: i64) {
    if let Err(e) = crab_core::config::write_atomically(path, &v.to_string()) {
        log::error(cat::SYNC, format!("could not save {path}: {e}"));
    }
}

async fn save_master() {
    let _ = tokio::task::spawn_blocking(fdb::save_changes_to_file).await;
}

/// Trackers a `/sync/conf` answer says the host serves (lowercase); `None` for hosts that
/// predate the field - then nothing is ever dropped.
pub(super) fn served_from_conf(v: &serde_json::Value) -> Option<HashSet<String>> {
    let list = v.get("trackers")?.as_array()?;
    Some(
        list.iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
    )
}

/// Local rows of bucket `key` to drop: tracker served by the host and allowed here, url absent
/// from the incoming bucket. Rows of trackers this client parses itself (not served) stay.
pub fn prune_plan(
    local: &fdb::ShardMap,
    incoming_urls: &HashSet<String>,
    served: &HashSet<String>,
    c: &AppOptions,
) -> Vec<String> {
    local
        .iter()
        .filter(|(url, t)| {
            let tracker = t.trackerName.to_lowercase();
            served.contains(&tracker)
                && c.synctrackers
                    .as_ref()
                    .map(|st| st.iter().any(|x| x.eq_ignore_ascii_case(&tracker)))
                    .unwrap_or(true)
                && !c
                    .disable_trackers
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&tracker))
                && !incoming_urls.contains(url.as_str())
        })
        .map(|(url, _)| url.clone())
        .collect()
}

/// A row the host sent slim (no title/tracker): only sid, pir and url.
fn is_slim(t: &TorrentDetails) -> bool {
    t.title.is_empty() && t.trackerName.is_empty()
}

/// Urls of slim rows in `incoming` that the local bucket does not have.
pub fn unknown_slim_urls(
    local: &fdb::ShardMap,
    incoming: &IndexMap<String, TorrentDetails>,
) -> Vec<String> {
    incoming
        .iter()
        .filter(|(u, t)| is_slim(t) && !local.contains_key(u.as_str()))
        .map(|(u, _)| u.clone())
        .collect()
}

/// `synctrackers` / `syncsport` as applied by [`filter_incoming`], for one row.
fn row_allowed(t: &TorrentDetails, c: &AppOptions) -> bool {
    if let Some(st) = &c.synctrackers {
        if !t.trackerName.is_empty() && !st.iter().any(|x| x == &t.trackerName) {
            return false;
        }
    }
    c.syncsport || !t.types.iter().any(|x| x == "sport")
}

/// One item of `/sync/fdb?key=`.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
struct BucketIn {
    #[serde(deserialize_with = "de::string")]
    Key: String,
    value: Option<IndexMap<String, TorrentDetails>>,
}

/// Buckets of a page whose slim rows include urls unknown here (checked against the local copy).
async fn buckets_with_unknown_slim(cols: &[CollectionIn]) -> anyhow::Result<Vec<String>> {
    let pairs: Vec<(String, IndexMap<String, TorrentDetails>)> = cols
        .iter()
        .filter(|c| !c.Key.is_empty())
        .filter_map(|c| {
            c.Value
                .as_ref()
                .and_then(|v| v.torrents.as_ref())
                .map(|t| (c.Key.clone(), t.clone()))
        })
        .filter(|(_, t)| t.values().any(is_slim))
        .collect();
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let keys = tokio::task::spawn_blocking(move || {
        pairs
            .into_iter()
            .filter(|(key, incoming)| {
                let local = if fdb::MASTER_DB.contains_key(key) {
                    fdb::open_read(key, false, false)
                } else {
                    fdb::ShardMap::new()
                };
                !unknown_slim_urls(&local, incoming).is_empty()
            })
            .map(|(key, _)| key)
            .collect()
    })
    .await?;
    Ok(keys)
}

/// Buckets already processed by the running [`refetch_buckets`] (progress for the check).
pub(super) static REFETCH_DONE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keep confirmed imports even when a later request interrupts the batch.
#[derive(Default)]
pub(super) struct Refetch {
    pub keys: Vec<String>,
    pub rows: usize,
    pub pruned: usize,
}

/// Only a full, successfully saved bucket may be pruned and acknowledged.
pub(super) async fn refetch_buckets(
    client: &Client<'_>,
    keys: Vec<String>,
    c: &AppOptions,
    prune: Option<&HashSet<String>>,
    report: &mut Refetch,
) -> anyhow::Result<()> {
    let planned = keys.len();
    for key in keys {
        let path = format!("/sync/fdb?key={}&exact=true", urlencoding::encode(&key));
        let items: Vec<BucketIn> = client.get(&path, 120, 100_000_000).await?;
        // Older hosts ignore exact=true and may return substring matches. A bucket may
        // also disappear after the digest. Never treat a missing value as a deletion.
        let Some(incoming) = items
            .into_iter()
            .find(|i| i.Key == key)
            .and_then(|i| i.value)
        else {
            continue;
        };
        if incoming.is_empty() || incoming.values().any(is_slim) {
            continue;
        }
        let urls: HashSet<String> = incoming.keys().cloned().collect();
        let torrents: Vec<TorrentDetails> = incoming
            .into_values()
            .filter(|t| row_allowed(t, c))
            .collect();
        let count = torrents.len();
        let saved =
            tokio::task::spawn_blocking(move || fdb::add_or_update_counted(&torrents)).await?;
        ensure!(saved == count, "could not save all rows of sync bucket");
        report.rows += saved;
        if let Some(served) = prune {
            let (bucket, served, options) = (key.clone(), served.clone(), c.clone());
            report.pruned += tokio::task::spawn_blocking(move || {
                prune_bucket(&bucket, &urls, &served, &options)
            })
            .await??;
            REFETCH_DONE.store(report.keys.len() + 1, Ordering::Relaxed);
        }
        report.keys.push(key);
    }
    ensure!(
        report.keys.len() == planned,
        "incomplete sync bucket response"
    );
    Ok(())
}

/// Heal buckets whose slim rows are unknown here; returns `(buckets, rows)` imported.
async fn heal_unknown_slim(
    client: &Client<'_>,
    cols: &[CollectionIn],
    c: &AppOptions,
) -> anyhow::Result<(usize, usize)> {
    let keys = buckets_with_unknown_slim(cols).await?;
    let mut report = Refetch::default();
    refetch_buckets(client, keys, c, None, &mut report).await?;
    Ok((report.keys.len(), report.rows))
}

/// Mirror the host's bucket stamp (`fileTime`) on the local masterDb after importing a
/// page, so the integrity check compares equal stamps instead of the local
/// "newest row updateTime", which differs whenever the host re-stamped a bucket (migrations,
/// deletions) without touching its rows.
pub(super) fn mirror_bucket_stamps(stamps: Vec<(String, i64)>) {
    for (key, ft) in stamps {
        if ft > 0 && fdb::MASTER_DB.contains_key(&key) {
            fdb::set_shard_raw(
                &key,
                crab_core::models::MasterDbShard {
                    updateTime: time::from_file_time_utc(ft),
                    fileTime: ft,
                },
            );
        }
    }
}

fn page_stamps(cols: &[CollectionIn]) -> Vec<(String, i64)> {
    cols.iter()
        .filter(|c| !c.Key.is_empty())
        .filter_map(|c| c.Value.as_ref().map(|v| (c.Key.clone(), v.fileTime)))
        .collect()
}

fn prune_bucket(
    key: &str,
    urls: &HashSet<String>,
    served: &HashSet<String>,
    c: &AppOptions,
) -> anyhow::Result<usize> {
    if !fdb::MASTER_DB.contains_key(key) {
        return Ok(0);
    }
    let plan = prune_plan(&fdb::open_read(key, false, false), urls, served, c);
    if plan.is_empty() {
        return Ok(0);
    }
    let drop: HashSet<String> = plan.into_iter().collect();
    let removed = fdb::retain_rows(key, |t| !drop.contains(&t.url));
    ensure!(removed == drop.len(), "could not prune sync bucket");
    Ok(removed)
}

/// Apply [`prune_plan`] to every bucket of a page; returns the number of dropped rows.
async fn prune_missing(
    cols: &[CollectionIn],
    served: Option<&HashSet<String>>,
    c: &AppOptions,
) -> anyhow::Result<usize> {
    let Some(served) = served else { return Ok(0) };
    let mut buckets: Vec<(String, HashSet<String>)> = Vec::new();
    for col in cols {
        let Some(torrents) = col.Value.as_ref().and_then(|v| v.torrents.as_ref()) else {
            continue;
        };
        if col.Key.is_empty() || torrents.is_empty() {
            continue;
        }
        buckets.push((col.Key.clone(), torrents.keys().cloned().collect()));
    }
    if buckets.is_empty() {
        return Ok(0);
    }
    let served = served.clone();
    let c = c.clone();
    tokio::task::spawn_blocking(move || {
        let mut removed = 0usize;
        for (key, urls) in buckets {
            removed += prune_bucket(&key, &urls, &served, &c)?;
        }
        Ok(removed)
    })
    .await?
}

pub(super) async fn import(torrents: Vec<TorrentDetails>) {
    if torrents.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || fdb::add_or_update(&torrents)).await;
}

/// Compact self-report for the host's client list (`X-CrabIndex-Status`): bucket count, health
/// signal counts, last integrity check, id index state.
pub(super) fn status_summary() -> String {
    let (errors, issues) = crab_core::hooks::health_counts()
        .map(|(e, w)| (e, e + w))
        .unwrap_or((0, 0));
    let check = super::check::last_report().map(|r| {
        serde_json::json!({ "at": r["at"], "ok": r["ok"], "remaining": r["remaining"], "missing": r["missing"], "mismatched": r["mismatched"], "extra": r["extra"] })
    });
    serde_json::json!({
        "buckets": fdb::MASTER_DB.len(),
        "issues": issues,
        "errors": errors,
        "idIndex": fdb::id_index::is_ready(),
        "check": check,
    })
    .to_string()
}

/// Retry delay after a failed cycle: 1, 2, 5, 10 minutes, never longer than `timeSync`.
pub fn retry_delay(failures: u32, time_sync_minutes: u64) -> Duration {
    let minutes = match failures {
        0 | 1 => 1,
        2 => 2,
        3 => 5,
        _ => 10,
    };
    Duration::from_secs(60 * minutes.min(time_sync_minutes.max(1)))
}

/// How a torrents cycle ended.
#[derive(Debug, PartialEq, Eq)]
pub enum CycleEnd {
    /// Reached the end of the remote feed (or nothing to do).
    Done,
    /// The sync host did not answer / the feed broke off: retry soon, not after `timeSync`.
    Unavailable,
}

/// Persistent position of the torrents worker.
#[derive(Debug)]
pub struct SyncState {
    pub lastsync: i64,
    pub starsync: i64,
}

impl Default for SyncState {
    fn default() -> Self {
        SyncState {
            lastsync: -1,
            starsync: -1,
        }
    }
}

fn save_torrents_checkpoint(st: &SyncState) {
    fdb::save_changes_to_file();
    if st.lastsync > 0 {
        write_checkpoint(LAST_SYNC_PATH, st.lastsync);
    }
    log::info(cat::SYNC, "saved state (lastsync.txt)");
}

async fn torrents_cycle(
    c: &AppOptions,
    syncapi: &str,
    st: &mut SyncState,
    ct: &CancellationToken,
) -> anyhow::Result<CycleEnd> {
    let cycle_start = Instant::now();
    let mut cycle_total = 0usize;
    let mut cycle_dropped = 0usize;
    let mut cycle_healed = 0usize;
    let mut end = CycleEnd::Done;
    log::info(cat::SYNC, format!("start / {}", now_str()));

    if st.lastsync == -1 && std::path::Path::new(LAST_SYNC_PATH).exists() {
        st.lastsync = read_checkpoint(LAST_SYNC_PATH)?;
    }

    let client = Client::new(syncapi, c, ct)?;
    let conf_json = client.conf().await?;
    if let Some(n) = conf_json.get("count").and_then(|x| x.as_i64()) {
        REMOTE_TORRENTS.store(n, Ordering::Relaxed);
    }
    let served = served_from_conf(&conf_json);
    if conf_json.get("fbd").and_then(|x| x.as_bool()) != Some(true) {
        log::warn(
            cat::SYNC,
            "remote /sync/conf missing fbd - upgrade syncapi host",
        );
    } else {
        if st.starsync == -1 && std::path::Path::new(STAR_SYNC_PATH).exists() {
            st.starsync = read_checkpoint(STAR_SYNC_PATH)?;
        }
        log::info(
            cat::SYNC,
            format!(
                "loaded state lastsync={} ({}) starsync={} ({})",
                st.lastsync,
                format_file_time(st.lastsync),
                st.starsync,
                format_file_time(st.starsync)
            ),
        );

        let mut reset = true;
        let mut last_save = Instant::now();
        let mut batch_index = 0i32;
        loop {
            batch_index += 1;
            let batch_start = Instant::now();
            let path = format!(
                "/sync/fdb/torrents?time={}&start={}",
                st.lastsync, st.starsync
            );
            let root: RootIn = client.get(&path, 300, 100_000_000).await?;

            if root.collections.is_none() {
                if reset {
                    reset = false;
                    if !sleep_ct(Duration::from_secs(60), ct).await {
                        return Err(Cancelled.into());
                    }
                    continue;
                }
                log::warn(
                    cat::SYNC,
                    "feed returned no collections twice - will retry in a few minutes",
                );
                end = CycleEnd::Unavailable;
                break;
            }

            let count = root.collections.as_ref().map(|v| v.len()).unwrap_or(0);
            if count > 0 {
                reset = true;
                let (torrents, by_tracker, by_sport) = filter_incoming(&root, c);
                if by_tracker > 0 || by_sport > 0 {
                    log::info(
                        cat::SYNC,
                        format!("  incoming {}; filtered out {by_tracker} by tracker, {by_sport} by sport", root.countread),
                    );
                }
                let n = torrents.len();
                import(torrents).await;
                cycle_total += n;
                let cols = root.collections.as_deref().unwrap_or(&[]);
                let (healed_b, healed_r) = heal_unknown_slim(&client, cols, c).await?;
                cycle_healed += healed_r;
                let dropped = prune_missing(cols, served.as_ref(), c).await?;
                cycle_dropped += dropped;
                let stamps = page_stamps(cols);
                tokio::task::spawn_blocking(move || mirror_bucket_stamps(stamps)).await?;
                log::info(
                    cat::SYNC,
                    format!(
                        "[{batch_index}] time={} ({}) | {n} torrents, refetched {healed_r} rows/{healed_b} buckets, dropped {dropped}, nextread={}, {}",
                        st.lastsync,
                        format_file_time(st.lastsync),
                        if root.nextread { "True" } else { "False" },
                        format_elapsed(batch_start.elapsed())
                    ),
                );

                if let Some(ft) = root
                    .collections
                    .as_ref()
                    .and_then(|v| v.last())
                    .and_then(|c| c.Value.as_ref())
                    .map(|v| v.fileTime)
                {
                    st.lastsync = ft;
                }

                if root.nextread {
                    if should_save_checkpoint(checkpoint_every(c), batch_index, &mut last_save) {
                        let snapshot = SyncState {
                            lastsync: st.lastsync,
                            starsync: st.starsync,
                        };
                        let _ = tokio::task::spawn_blocking(move || {
                            save_torrents_checkpoint(&snapshot)
                        })
                        .await;
                    }
                    continue;
                }
            }

            st.starsync = st.lastsync;
            write_checkpoint(STAR_SYNC_PATH, st.starsync);
            log::info(cat::SYNC, "saved state (starsync.txt)");
            break;
        }
    }

    save_master().await;
    write_checkpoint(LAST_SYNC_PATH, st.lastsync);
    log::info(
        cat::SYNC,
        format!("end / {} (cycle added {cycle_total} torrents, refetched {cycle_healed}, dropped {cycle_dropped} in {})", now_str(), format_elapsed(cycle_start.elapsed())),
    );
    Ok(end)
}

/// A pause inherited from another worker or a restart is not a new failure.
/// Recheck the configured host periodically in case syncapi changes.
async fn ready_config(ct: &CancellationToken) -> Option<Arc<AppOptions>> {
    loop {
        let c = conf();
        let Some(delay) = c.syncapi.as_deref().and_then(client::remaining) else {
            return Some(c);
        };
        if !sleep_ct(delay.min(Duration::from_secs(60)), ct).await {
            return None;
        }
    }
}

/// Torrents-mode worker loop.
pub async fn torrents(ct: CancellationToken) {
    if !sleep_ct(Duration::from_secs(20), &ct).await {
        return;
    }
    let mut st = SyncState::default();
    let mut failures: u32 = 0;
    while !ct.is_cancelled() {
        let Some(c) = ready_config(&ct).await else {
            return;
        };
        let syncapi = c.syncapi.clone().unwrap_or_default();
        if util::is_blank(&syncapi) {
            if !sleep_ct(Duration::from_secs(60), &ct).await {
                return;
            }
            continue;
        }

        let end = match torrents_cycle(&c, &syncapi, &mut st, &ct).await {
            Ok(end) => end,
            Err(e) => {
                if e.downcast_ref::<Cancelled>().is_some() || ct.is_cancelled() {
                    return;
                }
                if fdb::is_master_db_dirty() {
                    save_master().await;
                }
                if st.lastsync > 0 {
                    write_checkpoint(LAST_SYNC_PATH, st.lastsync);
                }
                log::error(cat::SYNC, format!("error / {} / {e}", now_str()));
                CycleEnd::Unavailable
            }
        };
        if end == CycleEnd::Unavailable {
            failures += 1;
            let delay = retry_delay(failures, conf().timeSync.max(20) as u64);
            let next = delay.max(client::remaining(&syncapi).unwrap_or_default());
            log::info(
                cat::SYNC,
                format!("next attempt in {} s (failure {failures})", next.as_secs()),
            );
            if !sleep_ct(delay, &ct).await {
                return;
            }
            continue;
        }
        failures = 0;

        let jitter = rand::thread_rng().gen_range(60..300u64);
        if !sleep_ct(Duration::from_secs(jitter), &ct).await {
            return;
        }
        let minutes = conf().timeSync.max(20) as u64;
        if !sleep_ct(Duration::from_secs(60 * minutes), &ct).await {
            return;
        }
    }
}

async fn spidr_cycle(syncapi: &str, c: &AppOptions, ct: &CancellationToken) -> anyhow::Result<()> {
    let mut lastsync_spidr: i64 = -1;
    let client = Client::new(syncapi, c, ct)?;
    let conf_json = client.conf().await?;
    if conf_json.get("spidr").and_then(|x| x.as_bool()) != Some(true) {
        return Ok(());
    }
    let served = served_from_conf(&conf_json);
    let mut cycle_dropped = 0usize;
    let mut cycle_healed = 0usize;
    let cycle_start = Instant::now();
    let mut cycle_total = 0usize;
    let mut batch_index = 0i32;
    let mut last_save = Instant::now();
    log::info(cat::SYNC_SPIDR, format!("start / {}", now_str()));

    loop {
        batch_index += 1;
        let batch_start = Instant::now();
        let path = format!("/sync/fdb/torrents?time={lastsync_spidr}&spidr=true");
        let root: RootIn = client.get(&path, 300, 100_000_000).await?;
        let cols = root
            .collections
            .as_deref()
            .ok_or_else(|| anyhow!("missing sync collections"))?;
        if cols.is_empty() {
            break;
        }
        let batch_count: usize = cols
            .iter()
            .map(|c| {
                c.Value
                    .as_ref()
                    .and_then(|v| v.torrents.as_ref())
                    .map(|t| t.len())
                    .unwrap_or(0)
            })
            .sum();
        let rows: Vec<TorrentDetails> = cols
            .iter()
            .filter_map(|c| c.Value.as_ref().and_then(|v| v.torrents.as_ref()))
            .flat_map(|t| t.values().cloned())
            .collect();
        import(rows).await;
        let (healed_b, healed_r) = heal_unknown_slim(&client, cols, c).await?;
        cycle_healed += healed_r;
        let dropped = prune_missing(cols, served.as_ref(), c).await?;
        cycle_dropped += dropped;
        let stamps = page_stamps(cols);
        tokio::task::spawn_blocking(move || mirror_bucket_stamps(stamps)).await?;

        cycle_total += batch_count;
        log::info(
            cat::SYNC_SPIDR,
            format!(
                "[{batch_index}] time={lastsync_spidr} ({}) | {} collections, {batch_count} torrents, refetched {healed_r} rows/{healed_b} buckets, dropped {dropped}, nextread={}, {}",
                format_file_time(lastsync_spidr),
                cols.len(),
                if root.nextread { "True" } else { "False" },
                format_elapsed(batch_start.elapsed())
            ),
        );
        if let Some(v) = cols.last().and_then(|c| c.Value.as_ref()) {
            lastsync_spidr = v.fileTime;
        }
        if root.nextread {
            if should_save_checkpoint(checkpoint_every(c), batch_index, &mut last_save) {
                save_master().await;
                log::info(cat::SYNC_SPIDR, "saved state (masterDb)");
            }
            continue;
        }
        break;
    }

    save_master().await;
    log::info(
        cat::SYNC_SPIDR,
        format!("end / {} (cycle added {cycle_total} torrents, refetched {cycle_healed}, dropped {cycle_dropped} in {})", now_str(), format_elapsed(cycle_start.elapsed())),
    );
    Ok(())
}

/// Spidr-mode worker loop.
pub async fn spidr(ct: CancellationToken) {
    while !ct.is_cancelled() {
        let c = conf();
        let minutes = c.timeSyncSpidr.max(20) as u64;
        if !sleep_ct(Duration::from_secs(60 * minutes), &ct).await {
            return;
        }
        let Some(c) = ready_config(&ct).await else {
            return;
        };
        let syncapi = c.syncapi.clone().unwrap_or_default();
        if util::is_blank(&syncapi) || !c.syncspidr {
            if !sleep_ct(Duration::from_secs(60), &ct).await {
                return;
            }
            continue;
        }
        if let Err(e) = spidr_cycle(&syncapi, &c, &ct).await {
            if e.downcast_ref::<Cancelled>().is_some() || ct.is_cancelled() {
                return;
            }
            if fdb::is_master_db_dirty() {
                save_master().await;
            }
            log::error(cat::SYNC_SPIDR, format!("error / {} / {e}", now_str()));
        }
    }
}

/// Both sync loops.
pub async fn run_worker(ct: CancellationToken) {
    log::info(cat::SYNC, "sync worker started");
    tokio::join!(torrents(ct.clone()), spidr(ct));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(tracker: &str, url: &str) -> TorrentDetails {
        TorrentDetails {
            trackerName: tracker.into(),
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn unknown_slim_urls_only_for_slim_rows_missing_locally() {
        let mut local = fdb::ShardMap::new();
        local.insert("known".into(), row("rutor", "known"));
        let mut incoming: IndexMap<String, TorrentDetails> = IndexMap::new();
        incoming.insert(
            "known".into(),
            TorrentDetails {
                url: "known".into(),
                sid: 1,
                ..Default::default()
            },
        );
        incoming.insert(
            "moved".into(),
            TorrentDetails {
                url: "moved".into(),
                sid: 2,
                ..Default::default()
            },
        );
        let mut full = row("rutor", "full-new");
        full.title = "t".into();
        incoming.insert("full-new".into(), full);
        assert_eq!(
            unknown_slim_urls(&local, &incoming),
            vec!["moved".to_string()]
        );

        let mut c = AppOptions::default();
        let mut sport = row("rutor", "s");
        sport.types = vec!["sport".into()];
        assert!(row_allowed(&sport, &c));
        c.syncsport = false;
        assert!(!row_allowed(&sport, &c));
        c.synctrackers = Some(vec!["kinozal".into()]);
        assert!(!row_allowed(&row("rutor", "x"), &c));
    }

    #[test]
    fn prune_plan_drops_only_served_rows_missing_from_bucket() {
        let mut local = fdb::ShardMap::new();
        local.insert("r1".into(), row("rutor", "r1"));
        local.insert("r2".into(), row("rutor", "r2"));
        local.insert("k1".into(), row("kinozal", "k1"));
        local.insert("own".into(), row("lostfilm", "own"));
        let incoming: HashSet<String> = ["r1".to_string()].into_iter().collect();
        let served: HashSet<String> = ["rutor".to_string(), "kinozal".to_string()]
            .into_iter()
            .collect();

        let mut c = AppOptions::default();
        let mut plan = prune_plan(&local, &incoming, &served, &c);
        plan.sort();
        assert_eq!(plan, vec!["k1".to_string(), "r2".to_string()]);

        c.synctrackers = Some(vec!["rutor".into()]);
        assert_eq!(
            prune_plan(&local, &incoming, &served, &c),
            vec!["r2".to_string()]
        );

        c.synctrackers = None;
        c.disable_trackers = vec!["KINOZAL".into()];
        assert_eq!(
            prune_plan(&local, &incoming, &served, &c),
            vec!["r2".to_string()]
        );

        assert!(served_from_conf(&serde_json::json!({"fbd": true})).is_none());
        let s = served_from_conf(&serde_json::json!({"trackers": ["Rutor", " kinozal "]}))
            .expect("list");
        assert!(s.contains("rutor") && s.contains("kinozal") && s.len() == 2);
    }

    #[test]
    fn retry_delay_backs_off_and_caps() {
        let m = |f, t| retry_delay(f, t).as_secs() / 60;
        assert_eq!(
            (m(1, 120), m(2, 120), m(3, 120), m(4, 120), m(9, 120)),
            (1, 2, 5, 10, 10)
        );
        assert_eq!(m(4, 5), 5, "never longer than timeSync");
        assert_eq!(m(1, 0), 1);
    }

    #[test]
    fn elapsed_format() {
        assert_eq!(
            format_elapsed(Duration::from_millis(3_723_450)),
            "01:02:03.4"
        );
        assert_eq!(format_elapsed(Duration::from_millis(59)), "00:00:00.0");
    }

    #[test]
    fn file_time_format_negative() {
        assert_eq!(format_file_time(-1), "-");
        let ft = time::to_file_time_utc(&chrono::Utc::now());
        assert_eq!(format_file_time(ft).len(), 19);
    }

    #[test]
    fn checkpoint_by_batch_and_time() {
        let mut last = Instant::now();
        assert!(!should_save_checkpoint(5, 3, &mut last));
        assert!(should_save_checkpoint(5, 5, &mut last));
        assert!(!should_save_checkpoint(0, 5, &mut last));
        let mut old = Instant::now() - Duration::from_secs(301);
        assert!(should_save_checkpoint(0, 1, &mut old));
    }

    #[test]
    fn incoming_filters() {
        let json = r#"{"nextread":true,"countread":3,"take":2000,"collections":[
            {"Key":"a:a","Value":{"time":"2024-01-01T00:00:00Z","fileTime":10,"torrents":{
                "u1":{"trackerName":"rutor","url":"u1","types":["movie"]},
                "u2":{"trackerName":"kinozal","url":"u2","types":["movie"]},
                "u3":{"trackerName":"rutor","url":"u3","types":["sport"]}}}}]}"#;
        let root: RootIn = serde_json::from_str(json).unwrap();
        let mut c = AppOptions::default();
        c.synctrackers = Some(vec!["rutor".into()]);
        c.syncsport = false;
        let (rows, by_tracker, by_sport) = filter_incoming(&root, &c);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, "u1");
        assert_eq!((by_tracker, by_sport), (1, 1));
    }

    #[test]
    fn null_collections_is_none() {
        let root: RootIn = serde_json::from_str(r#"{"nextread":false}"#).unwrap();
        assert!(root.collections.is_none());
        let root: RootIn = serde_json::from_str(r#"{"nextread":false,"collections":[]}"#).unwrap();
        assert_eq!(root.collections.map(|v| v.len()), Some(0));
    }
}
