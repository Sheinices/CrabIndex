// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! The fresh parse lock is the single writer. Reload the checkpoint on each
//! run so an interrupted request cannot lose a release that has left the feed.

use anyhow::{ensure, Context};
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_core::trackers::cycle;
use crab_core::util::magnet_xt_hash;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::io::ErrorKind;
use url::Url;

use super::super::FRESH_INTERVAL;
use super::feed::Release;
use super::{HashRun, TRACKER_NAME};

const MAX_PENDING: usize = 4096;
const PER_RUN: usize = 12;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Job {
    #[serde(flatten)]
    pub release: Release,
    revision: bool,
    failures: u8,
    next_try: DateTime<Utc>,
}

impl Job {
    pub fn defer(&mut self, now: DateTime<Utc>) {
        let minutes = (15 << self.failures.min(7)).min(1440);
        self.next_try = now + TimeDelta::minutes(minutes);
        self.failures = self.failures.saturating_add(1);
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Queue {
    pub pending: IndexMap<i32, Job>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<HashRun>,
}

#[derive(Default)]
pub(super) struct Added {
    pub queued: usize,
    pub known: usize,
    pub overflow: usize,
    pub invalid: usize,
}

pub(super) fn path(feed: &Url) -> String {
    // IDs belong to the site, not a particular account or feed query.
    let key = cycle::compute_fingerprint(&[feed.origin().ascii_serialization()]);
    format!("Data/temp/kinozal_hashQueue-{key}.json")
}

// Only a new checkpoint (or restoring one on startup) can reserve a turn.
// Polling archive status must never keep moving the deadline into the future.
struct Backlog {
    path: String,
    until: Option<DateTime<Utc>>,
}

static BACKLOG: Mutex<Option<Backlog>> = Mutex::new(None);

pub(super) fn archive_retry_at(feed: &Url) -> Option<DateTime<Utc>> {
    let path = path(feed);
    let mut backlog = BACKLOG.lock();
    if backlog.as_ref().is_none_or(|state| state.path != path) {
        let queue = Queue::load(&path).unwrap_or_default();
        *backlog = Some(queue.backlog(path, Utc::now()));
    }
    backlog.as_ref()?.until.filter(|until| *until > Utc::now())
}

impl Queue {
    pub fn load(path: &str) -> anyhow::Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("could not read RSS hash queue"),
        };
        let queue: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid RSS hash queue"))?;
        ensure!(
            queue.pending.len() <= MAX_PENDING
                && queue
                    .pending
                    .iter()
                    .all(|(&id, job)| id > 0 && job.release.valid()),
            "invalid RSS hash queue entries"
        );
        Ok(queue)
    }

    pub fn save(&self, path: &str) -> anyhow::Result<()> {
        cycle::write_json_atomic(path, self).context("could not save RSS hash queue")?;
        *BACKLOG.lock() = Some(self.backlog(path.to_owned(), Utc::now()));
        Ok(())
    }

    fn backlog(&self, path: String, now: DateTime<Utc>) -> Backlog {
        let ready = self.pending.values().any(|job| job.next_try <= now);
        Backlog {
            path,
            until: ready.then_some(now + FRESH_INTERVAL),
        }
    }

    pub fn next_try(&self) -> Option<DateTime<Utc>> {
        self.pending.values().map(|job| job.next_try).min()
    }

    pub fn add(
        &mut self,
        releases: IndexMap<i32, Release>,
        host: &str,
        now: DateTime<Utc>,
    ) -> Added {
        let mut added = Added::default();
        for (id, release) in releases {
            if let Some(job) = self.pending.get(&id) {
                let old = &job.release;
                if covers(&release, &old.title, old.published) {
                    // Repeated feed entries must not reset a failed attempt.
                    continue;
                }
            }
            let Some(row) = release.row(host, id) else {
                added.invalid += 1;
                continue;
            };
            let existing = lookup(id, &release, &row);
            if existing == Cached::Current {
                self.pending.shift_remove(&id);
                added.known += 1;
                continue;
            }
            if self.pending.len() >= MAX_PENDING && !self.pending.contains_key(&id) {
                added.overflow += 1;
                continue;
            }
            self.pending.insert(
                id,
                Job {
                    release,
                    revision: existing == Cached::Revision,
                    failures: 0,
                    next_try: now,
                },
            );
            added.queued += 1;
        }
        added
    }

    pub fn due(&self, now: DateTime<Utc>) -> Vec<i32> {
        let mut jobs: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, job)| job.next_try <= now)
            .collect();
        // Reserve part of each turn for the oldest waiting jobs, including
        // deferred releases even under a steady stream of new IDs.
        jobs.sort_by_key(|(&id, job)| {
            (
                job.failures > 0,
                job.revision,
                Reverse(job.release.published),
                Reverse(id),
            )
        });
        let split = jobs.len().min(PER_RUN * 2 / 3);
        jobs[split..].sort_by_key(|(_, job)| (job.next_try, job.release.published));
        jobs.into_iter().take(PER_RUN).map(|(&id, _)| id).collect()
    }
}

// RSS timestamps can drift a few seconds. HTML has only minute precision.
// A changed title or a later publication can be a new hash for the same ID.
fn covers(release: &Release, title: &str, published: DateTime<Utc>) -> bool {
    published > release.published
        || (title == release.title && release.published - published < TimeDelta::minutes(1))
}

#[derive(PartialEq, Eq)]
pub(super) enum Cached {
    New,
    Revision,
    Current,
}

// A dirty in-memory shard can contain a row whose last write failed. Only
// a persisted magnet for this exact topic can acknowledge a queued release.
pub(super) fn lookup(id: i32, release: &Release, row: &TorrentDetails) -> Cached {
    let key = fdb::id_index::lookup(TRACKER_NAME, id)
        .unwrap_or_else(|| fdb::key_db(&row.name, &row.originalname).into());
    if !fdb::master_db().contains_key(key.as_ref()) {
        return Cached::New;
    }
    let Some(rows) = fdb::read_shard(&fdb::path_db(&key)) else {
        return Cached::New;
    };
    let Some(old) = fdb::by_url_or_id(&rows, row) else {
        return Cached::New;
    };
    if magnet_xt_hash(&old.magnet).is_none() {
        return Cached::New;
    }
    if covers(release, &old.title, old.createTime) {
        Cached::Current
    } else {
        Cached::Revision
    }
}

/// Only carry metadata across a rename when the hash really is the same.
pub(super) fn merge(row: &mut TorrentDetails, old: &TorrentDetails) {
    if magnet_xt_hash(&row.magnet) != magnet_xt_hash(&old.magnet) {
        return;
    }
    // A rename can merge both the original bucket and a partial destination.
    // Do not replace richer fields from the first row with empty values.
    if old.size > 0.0 || row.sizeName.is_empty() {
        row.magnet.clone_from(&old.magnet);
        row.sid = old.sid;
        row.pir = old.pir;
        row.sizeName.clone_from(&old.sizeName);
    }
    if old.size > 0.0 && fdb::size_from_name(&old.sizeName) <= 0 {
        row.sizeName = format!("{} B", old.size as i64);
    }
    if old.ffprobe.is_some() {
        row.ffprobe.clone_from(&old.ffprobe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(published: DateTime<Utc>) -> Job {
        Job {
            release: Release {
                category: "8".into(),
                title: "Тест".into(),
                published,
            },
            revision: false,
            failures: 0,
            next_try: published,
        }
    }

    #[test]
    fn only_ready_jobs_reserve_another_fresh_turn() {
        let now = Utc::now();
        let mut queue = Queue::default();
        assert!(queue.backlog(String::new(), now).until.is_none());
        queue.pending.insert(1, job(now));
        assert_eq!(
            queue.backlog(String::new(), now).until,
            Some(now + FRESH_INTERVAL)
        );
        queue.pending[&1].defer(now);
        assert!(queue.backlog(String::new(), now).until.is_none());
    }

    #[test]
    fn later_revisions_replace_jobs_but_clock_jitter_cannot_reset_backoff() {
        let now = Utc::now();
        let mut queue = Queue::default();
        let mut failed = job(now);
        failed.defer(now);
        queue.pending.insert(42, failed);
        let same = job(now + TimeDelta::seconds(3));
        let releases = IndexMap::from([(42, same.release)]);
        queue.add(releases, "https://example.test", now);
        let bytes = serde_json::to_vec(&queue).unwrap();
        let queue: Queue = serde_json::from_slice(&bytes).unwrap();
        assert!(queue.due(now).is_empty());
        assert_eq!(queue.due(now + TimeDelta::minutes(15)), [42]);
        let release = &queue.pending[&42].release;
        assert!(!covers(release, "Другое название", now));
        assert!(!covers(release, "Тест", now - TimeDelta::hours(1)));
        assert!(covers(release, "Новее", now + TimeDelta::days(1)));
    }

    #[test]
    fn both_new_ids_and_old_retries_get_slots_within_the_budget() {
        let now = Utc::now();
        let mut queue = Queue::default();
        for id in 1..=100 {
            queue
                .pending
                .insert(id, job(now - TimeDelta::minutes(100 - i64::from(id))));
        }
        queue.pending[&1].failures = 5;
        queue.pending[&2].defer(now);
        queue.pending[&100].revision = true;
        let due = queue.due(now);
        assert_eq!(due.len(), PER_RUN);
        assert_eq!(due[0], 99);
        assert!(due.contains(&1));
        assert!(!due.contains(&2));
        let mut retry = job(now);
        for _ in 0..300 {
            retry.defer(now);
        }
        assert_eq!(retry.next_try, now + TimeDelta::days(1));
    }

    #[test]
    fn queue_identity_survives_query_changes_but_never_crosses_origins() {
        let path_for = |s: &str| path(&Url::parse(s).unwrap());
        let first = path_for("https://one.test/feed?token=private");
        assert!(!first.contains("private"));
        assert_eq!(first, path_for("https://one.test/rss.xml"));
        assert_ne!(first, path_for("https://two.test/rss.xml"));
    }
}
