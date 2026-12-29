// SPDX-License-Identifier: AGPL-3.0-or-later

//! Bounded retries for Atom topics that have left the first HTML page.
//! Persist only numeric IDs, revisions and retry times, never request URLs.

mod local;

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::TrackerSettings;
use crab_core::models::TorrentDetails;
use crab_core::net::Req;
use crab_core::parsing::parser_log;
use crab_core::trackers::cycle;
use crab_core::{fdb, trackers, util};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::super::{feed, forum, parser, TRACKER_NAME};
use super::{allow_request, Forum};

const PATH: &str = "Data/temp/rutracker_sizes.json";
const MAX_PENDING: usize = 2048;
const TOPIC_BUDGET: usize = 8;
const MAX_BACKFILL: usize = 256;

struct Backfill {
    recent: Vec<(i32, String)>,
    candidates: Arc<local::Candidates>,
}

static BACKFILL: Mutex<Option<Backfill>> = Mutex::new(None);

/// Read only the persisted queue for the configured forum and feed.
pub fn sizes_pending(settings: &TrackerSettings) -> usize {
    Queue::load(settings, true).len()
}

/// Carry recent incomplete rows from the startup/daily ID scan into the next
/// scheduled run, even if they have already disappeared from Atom.
#[derive(Default)]
pub struct SizeBackfill {
    recent: BinaryHeap<Reverse<(DateTime<Utc>, i32, String)>>,
    candidates: local::Candidates,
}

impl SizeBackfill {
    pub fn for_queue(settings: &TrackerSettings) -> Self {
        Self {
            candidates: local::Candidates::new(Queue::load(settings, true)),
            ..Self::default()
        }
    }

    pub fn observe(&mut self, id: i32, row: &TorrentDetails) {
        if row.size > 0.0 {
            self.candidates.observe(id, row);
            return;
        }
        if row.trackerName != TRACKER_NAME || id <= 0 {
            return;
        }
        if let Some(hash) = parser::infohash(&row.magnet) {
            self.recent.push(Reverse((row.updateTime, id, hash)));
            if self.recent.len() > MAX_BACKFILL {
                self.recent.pop();
            }
        }
    }

    pub fn publish(self, duplicates: &[fdb::id_index::Duplicate]) {
        let mut pending = IndexMap::new();
        for Reverse((_, id, hash)) in self.recent.into_sorted_vec() {
            pending.entry(id).or_insert(hash);
        }

        // Deduplication may have just supplied the size. Recheck only the
        // intersection with the bounded sample, without a second FileDB scan.
        let _pace = fdb::pace::scan();
        for duplicate in duplicates {
            let id = duplicate.id;
            if duplicate.tracker != TRACKER_NAME || !pending.contains_key(&id) {
                continue;
            }
            let Some(key) = fdb::id_index::lookup(TRACKER_NAME, id) else {
                continue;
            };
            let rows = fdb::open_read(&key, false, false);
            let missing = rows.iter().find(|(url, row)| {
                row.trackerName == TRACKER_NAME
                    && row.size <= 0.0
                    && fdb::torrent_id_from_url(TRACKER_NAME, url) == id
            });
            if let Some(hash) = missing.and_then(|(_, row)| parser::infohash(&row.magnet)) {
                pending.insert(id, hash);
            } else {
                pending.shift_remove(&id);
            }
        }
        *BACKFILL.lock() = Some(Backfill {
            recent: pending.into_iter().collect(),
            candidates: Arc::new(self.candidates),
        });
    }
}

#[derive(Serialize, Deserialize)]
struct Retry {
    hash: String,
    after: DateTime<Utc>,
    attempts: u8,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Queue {
    source: String,
    items: IndexMap<i32, Retry>,
}

impl Queue {
    pub fn load(settings: &TrackerSettings, scheduled: bool) -> Self {
        let source = cycle::compute_fingerprint(&[
            settings.host.clone(),
            settings.rq_host(),
            feed::base(settings).unwrap_or_default().to_owned(),
        ]);
        if scheduled {
            if let Some(mut queue) =
                trackers::read_json_file::<Self>(PATH).filter(|q| q.source == source)
            {
                queue
                    .items
                    .retain(|id, retry| *id > 0 && util::is_valid_hex40(&retry.hash));
                queue.items.truncate(MAX_PENDING);
                return queue;
            }
        }
        Self {
            source,
            items: IndexMap::new(),
        }
    }

    pub fn save(&self) {
        if let Err(error) = cycle::write_json_atomic(PATH, self) {
            parser_log::write(TRACKER_NAME, format!("Saving size retries failed: {error}"));
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn include_backfill(&mut self) -> Arc<local::Candidates> {
        let mut current = BACKFILL.lock();
        let Some(backfill) = current
            .as_mut()
            .filter(|b| b.candidates.matches_source(&self.source))
        else {
            return Arc::default();
        };
        let now = Utc::now();
        for (id, hash) in backfill.recent.drain(..) {
            if self.len() >= MAX_PENDING {
                break;
            }
            self.items.entry(id).or_insert(Retry {
                hash,
                after: now,
                attempts: 0,
            });
        }
        // Retain conflicts and retry failed saves until the next ID scan.
        backfill.candidates.clone()
    }

    pub fn observe(&mut self, forum: &Forum) {
        for target in forum.topics.values() {
            if target.id <= 0 {
                continue;
            }
            if !target.missing_size {
                self.items.shift_remove(&target.id);
                continue;
            }
            if self
                .items
                .get(&target.id)
                .is_some_and(|item| item.hash == target.hash)
            {
                continue;
            }
            if self.len() < MAX_PENDING || self.items.contains_key(&target.id) {
                // Try a listing first. If the time budget expires, individual
                // retries become eligible before the next hourly pass.
                self.items.insert(
                    target.id,
                    Retry {
                        hash: target.hash.clone(),
                        after: Utc::now() + TimeDelta::minutes(45),
                        attempts: 0,
                    },
                );
            }
        }
    }

    pub fn listed(&mut self, forum: &Forum) {
        let now = Utc::now();
        for target in forum.topics.values() {
            if let Some(item) = self.items.get_mut(&target.id) {
                if item.attempts == 0 {
                    item.after = now;
                }
            }
        }
    }

    pub fn resolved(&mut self, id: i32) {
        self.items.shift_remove(&id);
    }

    pub fn reserve(&self) -> usize {
        let now = Utc::now();
        self.items
            .values()
            .filter(|item| item.after <= now)
            .take(TOPIC_BUDGET)
            .count()
    }

    fn postpone(&mut self, id: i32, until: Option<DateTime<Utc>>) {
        if let Some(mut item) = self.items.shift_remove(&id) {
            let hours = (1 << item.attempts.min(5)).min(24);
            item.after = Utc::now() + TimeDelta::hours(hours);
            if let Some(until) = until {
                item.after = item.after.max(until);
            }
            item.attempts = item.attempts.saturating_add(1);
            // Put failures behind untried topics, including after a restart.
            self.items.insert(id, item);
        }
    }

    pub async fn fill(
        &mut self,
        settings: &TrackerSettings,
        ct: &CancellationToken,
        req: &Req,
        budget: usize,
        requests: &mut usize,
        filled: &mut usize,
    ) {
        let host = settings.rq_host();
        let now = Utc::now();
        let ids: Vec<_> = self
            .items
            .iter()
            .filter(|(_, item)| item.after <= now)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            if *requests >= budget.min(TOPIC_BUDGET) || ct.is_cancelled() {
                break;
            }
            let Some(key) = fdb::id_index::lookup(TRACKER_NAME, id) else {
                if fdb::id_index::is_ready() {
                    self.resolved(id);
                }
                continue;
            };
            let hash = &self.items[&id].hash;
            let Some(shard) = fdb::open_write(&key) else {
                self.postpone(id, None);
                continue;
            };
            // Legacy rows may use a different forum domain. Match their ID
            // locally, but only send requests to the configured source.
            let mut row = parser::ListedTopic::default();
            row.torrent.trackerName = TRACKER_NAME.to_owned();
            row.torrent.url = parser::topic_url(&settings.host, &id.to_string());
            let stored = shard.with_db(|rows| fdb::by_url_or_id(rows, &row.torrent));
            drop(shard);
            let Some(stored) = stored
                .filter(|t| t.size <= 0.0 && parser::infohash(&t.magnet).as_ref() == Some(hash))
            else {
                self.resolved(id);
                continue;
            };

            let request_url = settings.rq_host_uri(&row.torrent.url);
            if let Some(pause) = forum::topic_pause(&request_url) {
                self.postpone(id, Some(pause.until));
                continue;
            }
            if !allow_request(settings, &host, ct).await {
                break;
            }
            *requests += 1;
            let html = match forum::topic(&host, &request_url, req).await {
                Ok(html) => html,
                Err(forum::ReadError::Forum) => {
                    // Stop the host immediately. After the pause, let another
                    // topic go first even if this one keeps returning 429.
                    self.postpone(id, forum::retry_at(&host));
                    break;
                }
                Err(forum::ReadError::Topic(pause)) => {
                    self.postpone(id, Some(pause.until));
                    continue;
                }
                Err(forum::ReadError::Failed(_)) => {
                    self.postpone(id, None);
                    continue;
                }
            };

            if parser::read_topic_details(&mut row.torrent, &html).is_err()
                || parser::infohash(&row.torrent.magnet).as_ref() != Some(hash)
                || fdb::size_from_name(&row.torrent.sizeName) <= 0
            {
                self.postpone(id, None);
                continue;
            }
            row.torrent.url = stored.url;
            match super::update(&key, hash, row) {
                Some(changed) => {
                    *filled += usize::from(changed);
                    self.resolved(id);
                }
                None => self.postpone(id, None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backfill_keeps_only_recent_incomplete_rutracker_rows() {
        let mut batch = SizeBackfill::default();
        let now = Utc::now();
        let mut row = TorrentDetails {
            trackerName: TRACKER_NAME.to_owned(),
            magnet: format!("magnet:?xt=urn:btih:{}", "a".repeat(40)),
            ..Default::default()
        };
        for id in (1..=MAX_BACKFILL as i32 + 10).rev() {
            row.updateTime = now - TimeDelta::minutes(id.into());
            batch.observe(id, &row);
        }
        row.updateTime = now;
        row.size = 123.0;
        batch.observe(1000, &row);
        row.size = 0.0;
        row.trackerName = "another".into();
        batch.observe(1001, &row);
        row.trackerName = TRACKER_NAME.to_owned();
        row.magnet.clear();
        batch.observe(1002, &row);

        assert_eq!(batch.recent.len(), MAX_BACKFILL);
        for (index, Reverse((_, id, _))) in batch.recent.into_sorted_vec().into_iter().enumerate() {
            assert_eq!(id, index as i32 + 1);
        }
    }
}
