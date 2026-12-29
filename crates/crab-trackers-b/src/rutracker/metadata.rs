// SPDX-License-Identifier: AGPL-3.0-or-later

//! Complete Atom metadata after committing the feed. Listings and individual
//! size retries share one time and request budget.

mod sizes;

pub use sizes::{sizes_pending, SizeBackfill};

use chrono::{DateTime, Utc};
use crab_core::config::TrackerSettings;
use crab_core::models::TorrentDetails;
use crab_core::net::Req;
use crab_core::parsing::parser_log;
use crab_core::{conf, fdb, time, trackers};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use super::{forum, parser, TRACKER_NAME};

const MAX_REQUESTS: usize = 32;
const BUDGET: Duration = Duration::from_secs(300);
const RETRY_DELAY: Duration = Duration::from_secs(6 * 3600);

// One successful visit per supported forum. The source timestamp matters
// even when a later Atom replay preserves the original creation date in FileDB.
static VISITS: Lazy<Mutex<HashMap<String, Visit>>> = Lazy::new(|| Mutex::new(HashMap::new()));

struct Visit {
    host: String,
    newest: DateTime<Utc>,
    at: Instant,
}

struct Target {
    id: i32,
    key: String,
    hash: String,
    missing_size: bool,
}

struct Forum {
    newest: DateTime<Utc>,
    topics: HashMap<String, Target>,
}

#[derive(Default)]
pub(super) struct Batch {
    forums: HashMap<String, Forum>,
}

impl Batch {
    pub fn include(&mut self, cat: &str, updated: DateTime<Utc>, stored: &TorrentDetails) {
        let Some(hash) = parser::infohash(&stored.magnet) else {
            return;
        };
        let forum = self.forums.entry(cat.to_owned()).or_insert_with(|| Forum {
            newest: updated,
            topics: HashMap::new(),
        });
        forum.newest = forum.newest.max(updated);
        forum.topics.insert(
            stored.url.clone(),
            Target {
                id: fdb::torrent_id_from_url(TRACKER_NAME, &stored.url),
                key: fdb::key_db(&stored.name, &stored.originalname),
                hash,
                missing_size: stored.size <= 0.0,
            },
        );
    }

    fn pending(self, host: &str) -> Vec<(String, Forum)> {
        let visits = VISITS.lock();
        let mut pending = Vec::new();
        for (cat, forum) in self.forums {
            let previous = visits
                .get(&cat)
                .filter(|v| v.host == host && v.newest >= forum.newest)
                .map(|v| v.at);
            if previous.is_some_and(|at| at.elapsed() < RETRY_DELAY) {
                continue;
            }
            pending.push((previous, cat, forum));
        }
        // New and never-visited forums come first. For retries, rotate the
        // oldest visit to the front so a fixed request budget cannot starve it.
        pending.sort_by_key(|(previous, _, forum)| {
            let missing = forum.topics.values().any(|target| target.missing_size);
            (*previous, !missing, Reverse(forum.newest))
        });
        pending
            .into_iter()
            .take(MAX_REQUESTS)
            .map(|(_, cat, forum)| (cat, forum))
            .collect()
    }

    pub async fn refresh(
        self,
        settings: &TrackerSettings,
        ct: &CancellationToken,
        scheduled: bool,
        allow_html: bool,
    ) {
        let host = settings.rq_host();
        let deadline = tokio::time::Instant::now() + BUDGET;
        let mut queue = sizes::Queue::load(settings, scheduled);
        for forum in self.forums.values() {
            queue.observe(forum);
        }
        if scheduled {
            let candidates = queue.include_backfill();
            queue.save();
            let before = queue.len();
            let Ok(filled) =
                tokio::time::timeout_at(deadline, queue.fill_local(ct, candidates)).await
            else {
                parser_log::write(
                    TRACKER_NAME,
                    "Atom local sizes: metadata time budget reached",
                );
                return;
            };
            if queue.len() < before {
                queue.save();
                parser_log::write(
                    TRACKER_NAME,
                    format!(
                        "Atom local sizes: filled={filled}, alreadySized={}, sizesPending={}",
                        before - queue.len() - filled,
                        queue.len()
                    ),
                );
            }
        }
        if !allow_html || ct.is_cancelled() {
            return;
        }
        let forums = self.pending(&host);
        if forums.is_empty() && queue.len() == 0 {
            return;
        }
        let mut attempted = 0;
        let mut enriched = 0;
        let mut failed = 0;
        let mut requests = 0;
        let mut filled = 0;
        let req = Req::new().useproxy(settings.useproxy).cancel(ct);
        let work = async {
            let mut consecutive_failures = 0;
            for (cat, forum) in forums {
                if attempted >= MAX_REQUESTS - queue.reserve() {
                    break;
                }
                if !allow_request(settings, &host, ct).await {
                    return;
                }
                attempted += 1;
                let url = format!("{host}/forum/viewforum.php?f={cat}");
                let html = forum::get(&host, &url, &req).await;
                let Some(list) = html
                    .as_deref()
                    .and_then(|page| parser::parse_listing(page, &cat))
                else {
                    failed += 1;
                    consecutive_failures += 1;
                    if consecutive_failures >= 2 {
                        return;
                    }
                    continue;
                };
                consecutive_failures = 0;
                queue.listed(&forum);
                let mut retry = list.unreadable > 0;
                for row in list.torrents {
                    if ct.is_cancelled() {
                        return;
                    }
                    let Some(target) = forum.topics.get(&row.torrent.url) else {
                        continue;
                    };
                    let sized = fdb::size_from_name(&row.torrent.sizeName) > 0;
                    match update(&target.key, &target.hash, row) {
                        Some(changed) => {
                            enriched += usize::from(changed);
                            if sized {
                                queue.resolved(target.id);
                            }
                        }
                        None => retry = true,
                    }
                }
                if retry {
                    failed += 1;
                } else {
                    VISITS.lock().insert(
                        cat,
                        Visit {
                            host: host.clone(),
                            newest: forum.newest,
                            at: Instant::now(),
                        },
                    );
                }
            }
            queue
                .fill(
                    settings,
                    ct,
                    &req,
                    MAX_REQUESTS - attempted,
                    &mut requests,
                    &mut filled,
                )
                .await;
        };
        let timed_out = tokio::time::timeout_at(deadline, work).await.is_err();
        if scheduled {
            queue.save();
        }
        let pause = forum::retry_at(&host)
            .map(|until| format!(", forumDeferredUntil={}", until.to_rfc3339()))
            .unwrap_or_default();
        parser_log::write(
            TRACKER_NAME,
            format!(
                "Atom metadata: {enriched} topics enriched, {attempted} forums requested, \
                 {failed} incomplete, timeout={timed_out}, sizeRequests={requests}, \
                 sizesFilled={filled}, sizesPending={}{pause}",
                queue.len()
            ),
        );
    }
}

async fn allow_request(settings: &TrackerSettings, host: &str, ct: &CancellationToken) -> bool {
    if ct.is_cancelled() || forum::retry_at(host).is_some() {
        return false;
    }
    if trackers::throttle(TRACKER_NAME, settings.parse_delay(), ct)
        .await
        .is_err()
        || ct.is_cancelled()
        || forum::retry_at(host).is_some()
    {
        return false;
    }
    trackers::note_request(TRACKER_NAME);
    true
}

/// Check the revision again under the shard lock. The archive may have
/// completed another write while the HTTP request was in flight.
fn update(key: &str, hash: &str, row: parser::ListedTopic) -> Option<bool> {
    let shard = fdb::open_write(key)?;
    let size = &row.torrent.sizeName;
    let bytes = fdb::size_from_name(size);
    shard
        .update_metadata(TRACKER_NAME, &row.torrent.url, |stored| {
            if parser::infohash(&stored.magnet).as_deref() != Some(hash) {
                return false;
            }
            let from_topic = !row.torrent.magnet.is_empty();
            let new_size =
                bytes > 0 && (stored.size <= 0.0 || (!from_topic && size != &stored.sizeName));
            let sid = row.seeders.unwrap_or(stored.sid);
            let pir = row.leechers.unwrap_or(stored.pir);
            if !new_size && (sid, pir) == (stored.sid, stored.pir) {
                return false;
            }
            if new_size {
                stored.sizeName.clone_from(size);
                stored.size = bytes as f64;
            }
            if stored.sid == 0 && sid >= 2 && stored.ffprobe_tryingdata >= conf().tracksatempt {
                stored.ffprobe_tryingdata = 0;
            }
            stored.sid = sid;
            stored.pir = pir;
            stored.checkTime = time::now();
            true
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_goes_to_the_newest_eligible_forums_first() {
        let now = Utc::now();
        let mut batch = Batch::default();
        for number in 0..MAX_REQUESTS + 2 {
            batch.forums.insert(
                format!("test-{number}"),
                Forum {
                    newest: now - chrono::Duration::minutes(number as i64),
                    topics: HashMap::new(),
                },
            );
        }
        let host = "localhost";
        VISITS.lock().insert(
            "test-0".to_owned(),
            Visit {
                host: host.to_owned(),
                newest: now,
                at: Instant::now(),
            },
        );
        let pending = batch.pending(host);
        VISITS.lock().remove("test-0");
        assert_eq!(pending.len(), MAX_REQUESTS);
        for (index, (cat, _)) in pending.iter().enumerate() {
            assert_eq!(cat, &format!("test-{}", index + 1));
        }
    }
}
