// SPDX-License-Identifier: AGPL-3.0-or-later

//! Compact per-shard counters for the interval between full FileDB passes.
//! Replacing a whole shard handles duplicates, moves and deletions without
//! replaying individual insert/update events. Dates allow rollover at UTC midnight.

use chrono::{NaiveDate, NaiveTime};
use crab_core::conf;
use crab_core::fdb::{self, ShardMap};
use crab_core::models::TorrentDetails;
use indexmap::IndexMap;

use super::{db, TrackerStatsRow};

#[derive(Clone, Copy)]
pub(super) enum Track {
    Excluded,
    Error,
    Confirmed,
    Waiting,
}

impl Track {
    pub(super) fn of(t: &TorrentDetails) -> Self {
        if db::the_bad(&t.types) || t.magnet.is_empty() {
            Self::Excluded
        } else if t.ffprobe_tryingdata >= conf().tracksatempt {
            Self::Error
        } else if db::has_track_for_torrent(t) {
            Self::Confirmed
        } else {
            Self::Waiting
        }
    }
}

struct Entry {
    tracker: u32,
    created: NaiveDate,
    updated: NaiveDate,
    checked: NaiveDate,
    track: Track,
}

#[derive(Default)]
pub(super) struct Cache {
    names: IndexMap<String, String>,
    shards: Vec<Box<[Entry]>>,
}

impl Cache {
    pub fn replace(&mut self, key: &str, rows: &ShardMap) {
        let id = fdb::id_index::intern(key) as usize;
        if id >= self.shards.len() {
            self.shards.resize_with(id + 1, Box::default);
        }
        let mut entries = Vec::with_capacity(rows.len());
        for t in rows.values().filter(|t| !t.trackerName.is_empty()) {
            let name = self.names.entry(t.trackerName.to_lowercase());
            let tracker = name.index() as u32;
            name.or_insert_with(|| t.trackerName.clone());
            entries.push(Entry {
                tracker,
                created: t.createTime.date_naive(),
                updated: t.updateTime.date_naive(),
                checked: t.checkTime.date_naive(),
                track: Track::of(t),
            });
        }
        self.shards[id] = entries.into_boxed_slice();
    }

    pub fn refresh(&mut self) -> bool {
        let changes = fdb::take_stats_changes(true);
        if changes.is_empty() {
            return false;
        }
        let _pace = fdb::pace::scan();
        for key in changes {
            if fdb::MASTER_DB.contains_key(&key) {
                let shard = fdb::open_read(&key, false, false);
                self.replace(&key, &shard);
            } else {
                self.replace(&key, &ShardMap::new());
            }
        }
        true
    }

    pub fn totals(&self, today: NaiveDate) -> IndexMap<String, TrackerStatsRow> {
        let mut counters: Vec<_> = self
            .names
            .values()
            .map(|n| TrackerStatsRow::new(n))
            .collect();
        for entry in self.shards.iter().flatten() {
            counters[entry.tracker as usize].add(
                entry.created.and_time(NaiveTime::MIN).and_utc(),
                entry.updated >= today,
                entry.checked >= today,
                entry.created >= today,
                entry.track,
            );
        }
        self.names
            .keys()
            .cloned()
            .zip(counters)
            .filter(|(_, row)| row.all_torrents > 0)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn rollover_and_replacements_use_current_rows_only() {
        let mut cache = Cache::default();
        let date = Utc.with_ymd_and_hms(2026, 12, 13, 23, 59, 59).unwrap();
        let mut item = TorrentDetails::new("RuTracker", &["sport"], "url", "Match");
        item.createTime = date;
        item.updateTime = date;
        item.checkTime = date;
        let mut rows = ShardMap::new();
        rows.insert(item.url.clone(), item);
        cache.replace("match:match", &rows);
        assert_eq!(cache.totals(date.date_naive())["rutracker"].new_tor, 1);

        let tomorrow = date.date_naive().succ_opt().unwrap();
        let totals = cache.totals(tomorrow);
        let row = &totals["rutracker"];
        assert_eq!((row.new_tor, row.update, row.check), (0, 0, 0));
        assert_eq!(row.last_new_tor.date_naive(), date.date_naive());
        assert_eq!(row.all_torrents, 1);

        rows["url"].checkTime = date + chrono::Duration::minutes(1);
        cache.replace("match:match", &rows);
        assert_eq!(cache.totals(tomorrow)["rutracker"].check, 1);
        cache.replace("match:match", &ShardMap::new());
        assert!(cache.totals(tomorrow).is_empty());
    }
}
