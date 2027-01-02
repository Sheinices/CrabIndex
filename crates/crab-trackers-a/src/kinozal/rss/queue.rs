// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! The fresh parse lock is the single writer. Reload the checkpoint on each
//! run so an interrupted request cannot lose a release that has left page zero.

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

use super::super::{parser, source, ALL_CATEGORIES, FRESH_INTERVAL};
use super::feed::Release;
use super::{HashRun, TRACKER_NAME};

const MAX_PENDING: usize = 4096;
const PER_RUN: usize = 12;
const PACED_FRESH: usize = 2;
const OLD_JOB_EVERY: u8 = 4;
const TURN_SLACK: TimeDelta = TimeDelta::minutes(1);

/// Only fields supplied by the listing. Rebuild URLs from the active origin.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlFields {
    size_name: String,
    sid: i32,
    pir: i32,
    mixed: bool,
}

impl HtmlFields {
    fn valid(&self) -> bool {
        !self.size_name.is_empty() && self.size_name.len() <= 128 && self.sid >= 0 && self.pir >= 0
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Job {
    #[serde(flatten)]
    pub release: Release,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    html: Option<HtmlFields>,
    pub revision: bool,
    failures: u8,
    next_try: DateTime<Utc>,
}

impl Job {
    pub fn row(&self, host: &str, id: i32) -> Option<TorrentDetails> {
        let mut row = self.release.row(host, id)?;
        if let Some(html) = &self.html {
            row.sizeName.clone_from(&html.size_name);
            row.sid = html.sid;
            row.pir = html.pir;
        }
        Some(row)
    }

    pub fn listing_category(&self) -> &str {
        if self.html.as_ref().is_some_and(|html| html.mixed) {
            ALL_CATEGORIES
        } else {
            &self.release.category
        }
    }

    pub fn current(&self, id: i32, row: &TorrentDetails) -> bool {
        lookup(id, &self.release, row) == Cached::Current
    }

    pub fn save(&self, row: TorrentDetails) -> bool {
        if self.html.is_none() {
            return fdb::upsert_partial(row, merge);
        }
        fdb::upsert_partial(row, |row, old| {
            // A complete HTML listing has fresh size and peer counts.
            if old.ffprobe.is_some() && magnet_xt_hash(&row.magnet) == magnet_xt_hash(&old.magnet) {
                row.ffprobe.clone_from(&old.ffprobe);
            }
        })
    }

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
    // Alternate only eligible recovery turns. The HTTP streak is reset by a
    // successful hash, even if the very next listing receives another 429.
    #[serde(default)]
    pub listing_first_after_429: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pacing: Option<Pacing>,
}

/// Only the scheduled fresh parser advances these times. Reading the status,
/// restarting or retrying a cron request must not create a new allowance.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pacing {
    until: DateTime<Utc>,
    next_turn: DateTime<Utc>,
    last_listing: Option<DateTime<Utc>>,
    turn: u8,
}

#[derive(Default)]
pub(super) struct Added {
    pub queued: usize,
    pub known: usize,
    pub overflow: usize,
    pub invalid: usize,
}

pub(super) fn path(site: &Url) -> String {
    // IDs belong to the site, not a particular account or feed query.
    let key = cycle::compute_fingerprint(&[site.origin().ascii_serialization()]);
    format!("Data/temp/kinozal_hashQueue-{key}.json")
}

// Only a new checkpoint (or restoring one on startup) can reserve a turn.
// Polling archive status must never keep moving the deadline into the future.
struct Backlog {
    path: String,
    until: Option<DateTime<Utc>>,
}

static BACKLOG: Mutex<Option<Backlog>> = Mutex::new(None);

pub(super) fn archive_retry_at(site: &Url) -> Option<DateTime<Utc>> {
    let path = path(site);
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
            Err(error) => return Err(error).context("could not read Kinozal hash queue"),
        };
        let queue: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid Kinozal hash queue"))?;
        ensure!(
            queue.pending.len() <= MAX_PENDING
                && queue.pending.iter().all(|(&id, job)| {
                    id > 0 && job.release.valid() && job.html.as_ref().is_none_or(HtmlFields::valid)
                }),
            "invalid Kinozal hash queue entries"
        );
        Ok(queue)
    }

    pub fn save(&self, path: &str) -> anyhow::Result<()> {
        cycle::write_json_atomic(path, self).context("could not save Kinozal hash queue")?;
        *BACKLOG.lock() = Some(self.backlog(path.to_owned(), Utc::now()));
        Ok(())
    }

    fn backlog(&self, path: String, now: DateTime<Utc>) -> Backlog {
        let ready = self.pending.values().any(|job| job.next_try <= now);
        // An archive burst would undo the slower pace even on an empty
        // listing. Release the reservation if fresh cron stops running.
        let reserved = self.pacing.as_ref().and_then(|pace| {
            let end = pace.next_turn.checked_add_signed(FRESH_INTERVAL)?;
            Some(end.min(pace.until))
        });
        Backlog {
            path,
            until: ready.then_some(now + FRESH_INTERVAL).max(reserved),
        }
    }

    pub fn paced_until(&self) -> Option<DateTime<Utc>> {
        self.pacing.as_ref().map(|pace| pace.until)
    }

    pub fn next_turn(&self) -> Option<DateTime<Utc>> {
        self.pacing
            .as_ref()
            .map(|pace| pace.next_turn.min(pace.until))
    }

    /// Reserve the turn before either the opening hash or the listing. Leave
    /// a minute of slack for variations in the quarter-hour cron start time.
    pub fn start_turn(&mut self, host: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let Some(until) = source::pacing_until(host, self.paced_until(), now) else {
            self.pacing = None;
            return None;
        };
        let pace = self.pacing.get_or_insert(Pacing {
            until,
            next_turn: now,
            last_listing: None,
            turn: 0,
        });
        pace.until = until;
        if pace.next_turn > now {
            return Some(pace.next_turn.min(until));
        }
        pace.next_turn = now + FRESH_INTERVAL - TURN_SLACK;
        pace.turn = (pace.turn % OLD_JOB_EVERY) + 1;
        None
    }

    /// A successful empty listing also advances the next discovery time.
    pub fn record_listing(&mut self, now: DateTime<Utc>) -> bool {
        let Some(pace) = &mut self.pacing else {
            return false;
        };
        pace.last_listing = Some(now);
        true
    }

    pub fn reuse_listing(&self, now: DateTime<Utc>) -> bool {
        let Some(last) = self.pacing.as_ref().and_then(|pace| pace.last_listing) else {
            return false;
        };
        // A mixed HTML listing covers only the most recent 50 rows. Refresh
        // sooner if we would otherwise spend the turn entirely on revisions.
        let has_new = self
            .pending
            .values()
            .any(|job| !job.revision && job.failures == 0 && job.next_try <= now);
        let interval = if has_new {
            TimeDelta::hours(2)
        } else {
            TimeDelta::minutes(30)
        };
        now - last < interval - TURN_SLACK
    }

    /// Two fresh requests each quarter hour, plus one older job each hour.
    /// Cache hits don't use this allowance. Bound the number of disk lookups
    /// separately in due() even if every entry turns out to be cached.
    pub fn request_limit(&self) -> usize {
        match &self.pacing {
            Some(pace) => PACED_FRESH + usize::from(pace.turn == OLD_JOB_EVERY),
            None => PER_RUN,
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
                    html: None,
                    revision: existing == Cached::Revision,
                    failures: 0,
                    next_try: now,
                },
            );
            added.queued += 1;
        }
        added
    }

    /// False means the page could not be fully queued. Still process the
    /// existing jobs so that the next listing has room for more releases.
    pub fn add_html(
        &mut self,
        id: i32,
        item: parser::ListingRow,
        mixed: bool,
        revision: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let row = item.row;
        let release = Release {
            category: item.category.to_owned(),
            title: row.title,
            published: row.createTime,
        };
        ensure!(id > 0 && release.valid(), "invalid HTML hash job");
        let html = HtmlFields {
            size_name: row.sizeName,
            sid: row.sid,
            pir: row.pir,
            mixed,
        };
        ensure!(html.valid(), "invalid HTML listing metadata");
        if let Some(job) = self.pending.get_mut(&id) {
            let old = &job.release;
            if old.published - release.published >= TimeDelta::minutes(1) {
                return Ok(true);
            }
            if covers(&release, &old.title, old.published)
                && old.title == release.title
                && job
                    .html
                    .as_ref()
                    .is_none_or(|prev| prev.size_name == html.size_name)
            {
                // Refresh peers without turning a repeated listing into an
                // immediate retry. A size change is a real revision.
                job.release.category = release.category;
                job.html = Some(html);
                return Ok(true);
            }
        }
        if self.pending.len() >= MAX_PENDING && !self.pending.contains_key(&id) {
            return Ok(false);
        }
        self.pending.insert(
            id,
            Job {
                release,
                html: Some(html),
                revision,
                failures: 0,
                next_try: now,
            },
        );
        Ok(true)
    }

    pub fn due(&self, now: DateTime<Utc>, used: usize) -> Vec<i32> {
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
        // The opening hash counts towards the same batch. Move only one
        // old job forward on a paced turn, keeping the other new releases
        // first in line to replace any cache hits.
        match &self.pacing {
            Some(pace) if pace.turn == OLD_JOB_EVERY => {
                let split = jobs.len().min(PACED_FRESH.saturating_sub(used));
                let oldest = jobs
                    .iter()
                    .enumerate()
                    .skip(split)
                    .min_by_key(|(_, (_, job))| (job.next_try, job.release.published));
                if let Some((index, _)) = oldest {
                    jobs[split..=index].rotate_right(1);
                }
            }
            Some(_) => {}
            None => {
                let split = jobs.len().min((PER_RUN * 2 / 3).saturating_sub(used));
                jobs[split..].sort_by_key(|(_, job)| (job.next_try, job.release.published));
            }
        }
        jobs.into_iter()
            .take(PER_RUN.saturating_sub(used))
            .map(|(&id, _)| id)
            .collect()
    }
}

// RSS timestamps can drift a few seconds. HTML has only minute precision.
// A changed title or a later publication can be a new hash for the same ID.
fn covers(release: &Release, title: &str, published: DateTime<Utc>) -> bool {
    published > release.published
        || (title == release.title && release.published - published < TimeDelta::minutes(1))
}

fn covers_html(old: &TorrentDetails, row: &TorrentDetails) -> bool {
    // HTML rounds to minutes. An RSS timestamp with seconds from the
    // same minute must not hide an actual change in size or title.
    old.createTime - row.createTime >= TimeDelta::minutes(1)
        || parser::should_skip_hash_fetch(old, row)
}

#[derive(PartialEq, Eq)]
enum Cached {
    New,
    Revision,
    Current,
}

// A dirty in-memory shard can contain a row whose last write failed. Only
// a persisted magnet for this exact topic can acknowledge a queued release.
fn lookup(id: i32, release: &Release, row: &TorrentDetails) -> Cached {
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
    let current = if row.sizeName.is_empty() {
        covers(release, &old.title, old.createTime)
    } else {
        covers_html(&old, row)
    };
    if current {
        Cached::Current
    } else {
        Cached::Revision
    }
}

/// Only carry metadata across a rename when the hash really is the same.
fn merge(row: &mut TorrentDetails, old: &TorrentDetails) {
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
            html: None,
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
        assert!(queue.due(now, 0).is_empty());
        assert_eq!(queue.due(now + TimeDelta::minutes(15), 0), [42]);
        let release = &queue.pending[&42].release;
        assert!(!covers(release, "Другое название", now));
        assert!(!covers(release, "Тест", now - TimeDelta::hours(1)));
        assert!(covers(release, "Новее", now + TimeDelta::days(1)));
    }

    #[test]
    fn html_peers_preserve_backoff_but_a_new_size_requires_a_fresh_hash() {
        let now = Utc::now();
        let host = "https://example.test";
        let mut queue = Queue::default();
        let mut rss = job(now + TimeDelta::seconds(23));
        rss.defer(now);
        queue.pending.insert(42, rss);
        let listing = |size: &str, sid: i32| {
            let mut row = job(now).release.row(host, 42).unwrap();
            row.sizeName = size.into();
            row.sid = sid;
            parser::ListingRow { category: "8", row }
        };
        for sid in [1, 7] {
            queue
                .add_html(42, listing("1 ГБ", sid), true, false, now)
                .unwrap();
        }
        assert!(queue.due(now, 0).is_empty());
        assert_eq!(queue.pending[&42].failures, 1);
        assert_eq!(queue.next_try(), Some(now + TimeDelta::minutes(15)));
        let mut old = queue.pending[&42].row(host, 42).unwrap();
        assert_eq!(old.sid, 7);
        old.magnet = format!("magnet:?xt=urn:btih:{:040X}", 42);
        assert!(covers_html(&old, &listing("1 ГБ", 8).row));

        let changed = listing("2 ГБ", 8);
        assert!(!covers_html(&old, &changed.row));
        queue.add_html(42, changed, true, true, now).unwrap();
        assert_eq!(queue.due(now, 0), [42]);
        assert_eq!(queue.pending[&42].failures, 0);
        let mut stale = listing("1 ГБ", 1);
        stale.row.createTime -= TimeDelta::hours(1);
        assert!(covers_html(&old, &stale.row));
        queue.add_html(42, stale, true, true, now).unwrap();
        assert_eq!(queue.pending[&42].row(host, 42).unwrap().sizeName, "2 ГБ");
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
        let due = queue.due(now, 0);
        assert_eq!(due.len(), PER_RUN);
        assert_eq!(due[0], 99);
        assert!(due.contains(&1));
        assert!(!due.contains(&2));
        queue.pending.shift_remove(&due[0]);
        assert_eq!(queue.due(now, 1), due[1..]);
        assert!(queue.due(now, PER_RUN).is_empty());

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
