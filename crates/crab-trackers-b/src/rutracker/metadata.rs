// SPDX-License-Identifier: AGPL-3.0-or-later

//! Fill missing Atom metadata from one listing per forum. The hourly feed
//! commits first, so an unavailable forum cannot hold up other feeds.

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

const MAX_FORUMS: usize = 32;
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
    key: String,
    hash: String,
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
                key: fdb::key_db(&stored.name, &stored.originalname),
                hash,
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
        pending.sort_by_key(|(previous, _, forum)| (*previous, Reverse(forum.newest)));
        pending
            .into_iter()
            .take(MAX_FORUMS)
            .map(|(_, cat, forum)| (cat, forum))
            .collect()
    }

    pub async fn refresh(self, settings: &TrackerSettings, ct: &CancellationToken) {
        let host = settings.rq_host();
        let forums = self.pending(&host);
        if forums.is_empty() {
            return;
        }
        let mut attempted = 0;
        let mut enriched = 0;
        let mut failed = 0;
        let req = Req::new().useproxy(settings.useproxy).cancel(ct);
        let work = async {
            let mut consecutive_failures = 0;
            for (cat, forum) in forums {
                if ct.is_cancelled() || forum::retry_at(&host).is_some() {
                    break;
                }
                if trackers::throttle(TRACKER_NAME, settings.parse_delay(), ct)
                    .await
                    .is_err()
                {
                    break;
                }
                if forum::retry_at(&host).is_some() {
                    break;
                }
                trackers::note_request(TRACKER_NAME);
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
                        break;
                    }
                    continue;
                };
                consecutive_failures = 0;
                let mut retry = list.unreadable > 0;
                for row in list.torrents {
                    if ct.is_cancelled() {
                        return;
                    }
                    let Some(target) = forum.topics.get(&row.torrent.url) else {
                        continue;
                    };
                    match update(target, row) {
                        Some(true) => enriched += 1,
                        Some(false) => {}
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
        };
        let timed_out = tokio::time::timeout(BUDGET, work).await.is_err();
        parser_log::write(
            TRACKER_NAME,
            format!(
                "Atom metadata: {enriched} topics enriched, {attempted} forums requested, \
                 {failed} incomplete, timeout={timed_out}"
            ),
        );
    }
}

/// Only update the exact revision we just indexed. The archive can finish
/// another write while the listing is in flight.
fn update(target: &Target, row: parser::ListedTopic) -> Option<bool> {
    let shard = fdb::open_write(&target.key)?;
    let now = time::now();
    let changed = shard.modify(|rows| {
        let Some(stored) = rows.get_mut(&row.torrent.url) else {
            return false;
        };
        if parser::infohash(&stored.magnet).as_ref() != Some(&target.hash) {
            return false;
        }
        let size = &row.torrent.sizeName;
        let new_size = !size.is_empty() && (stored.size <= 0.0 || size != &stored.sizeName);
        let sid = row.seeders.unwrap_or(stored.sid);
        let pir = row.leechers.unwrap_or(stored.pir);
        if !new_size && (sid, pir) == (stored.sid, stored.pir) {
            return false;
        }
        if new_size {
            stored.sizeName.clone_from(size);
            stored.size = fdb::size_from_name(size) as f64;
        }
        if stored.sid == 0 && sid >= 2 && stored.ffprobe_tryingdata >= conf().tracksatempt {
            stored.ffprobe_tryingdata = 0;
        }
        stored.sid = sid;
        stored.pir = pir;
        stored.checkTime = now;
        stored.updateTime = now;
        true
    });
    if changed {
        if !shard.save_now() {
            return None;
        }
        shard.with_db(|rows| {
            if rows
                .get(&row.torrent.url)
                .is_some_and(|t| t.updateTime == now)
            {
                fdb::set_shard(&target.key, time::now());
            }
        });
    }
    Some(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_goes_to_the_newest_eligible_forums_first() {
        let now = Utc::now();
        let mut batch = Batch::default();
        for number in 0..MAX_FORUMS + 2 {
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
        assert_eq!(pending.len(), MAX_FORUMS);
        for (index, (cat, _)) in pending.iter().enumerate() {
            assert_eq!(cat, &format!("test-{}", index + 1));
        }
    }
}
