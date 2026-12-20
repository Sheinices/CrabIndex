// SPDX-License-Identifier: AGPL-3.0-or-later

use chrono::{Duration, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb::{self, id_index};
use crab_core::models::TorrentDetails;
use std::fs;

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn seed(id: i32, name: &str, hash: &str, size: &str, age: i64) -> (String, String) {
    let url = format!("https://example.test/forum/viewtopic.php?t={id}");
    let mut row = TorrentDetails::new("rutracker", &["sport"], &url, name);
    row.name = name.to_owned();
    row.originalname = row.name.clone();
    row.magnet = format!("magnet:?xt=urn:btih:{hash}");
    row.updateTime = Utc::now() - Duration::days(age);
    row.sizeName = size.to_owned();
    if !size.is_empty() && age > 1 {
        row.sid = 9;
        row.pir = 4;
    }
    fdb::update_full_details(&mut row);

    // Reproduce an existing FileDB on restart, without notifying the live index.
    let key = fdb::key_db(name, name);
    fdb::set_shard(&key, row.updateTime);
    let mut db = fdb::ShardMap::new();
    db.insert(url.clone(), row);
    fdb::write_gz_json(&fdb::path_db(&key), &db);
    (key, url)
}

#[test]
fn startup_recovers_matching_revisions_before_removing_older_buckets() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-recovery-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let mut options = AppOptions::default();
    options.evercache.enable = false;
    options.logFdb = false;
    set_current(options);

    let (old, url) = seed(1, "Previous", HASH, "9 GB", 2);
    let (new, _) = seed(1, "Renamed", &HASH.to_uppercase(), "", 1);
    let stamp = fdb::master_db().get(&new).unwrap().updateTime;
    seed(2, "Old version", HASH, "3 GB", 2);
    let (replaced, second) = seed(2, "New version", &"b".repeat(40), "", 1);
    seed(3, "Old peers", HASH, "8 GB", 2);
    let (known, third) = seed(3, "Explicit zero", HASH, "8 GB", 1);
    let (unseen, fourth) = seed(4, "Not scanned yet", HASH, "2 GB", 2);

    // The destination isn't in the snapshot. Write it before the scan has
    // reached the old ID and require the very first scan to find both copies.
    let (count, duplicates) = id_index::build_with(|id, row| {
        if id == 4 {
            assert!(id_index::lookup("rutracker", id).is_none());
            let mut arrived = row.clone();
            arrived.name = "Live arrival".into();
            arrived.originalname = arrived.name.clone();
            arrived.sizeName.clear();
            arrived.size = 0.0;
            arrived.updateTime = Utc::now();
            fdb::add_or_update(&[arrived]);
        }
    });
    assert_eq!((count, duplicates.len()), (7, 4));
    let blocked = format!("{}.tmp", fdb::path_db(&new));
    fs::create_dir(&blocked).unwrap();
    assert_eq!(fdb::dedupe_ids(&duplicates), 3);
    assert_eq!(fdb::open_read(&old, false, false)[&url].sid, 9);
    assert_eq!(fdb::open_read(&new, false, false)[&url].size, 0.0);
    assert_eq!(fdb::master_db().get(&new).unwrap().updateTime, stamp);
    fs::remove_dir(&blocked).unwrap();

    // The survivor is now writable, but the old bucket cannot be emptied.
    // Its row and master entry must both remain visible for the next cleanup.
    let blocked_source = format!("{}.tmp", fdb::path_db(&old));
    fs::create_dir(&blocked_source).unwrap();
    assert_eq!(fdb::dedupe_ids(&duplicates), 0);
    assert_eq!(fdb::open_read(&new, false, false)[&url].sizeName, "9 GB");
    assert!(fdb::master_db().contains_key(&old));
    assert_eq!(fdb::open_read(&old, false, false)[&url].sid, 9);
    fs::remove_dir(&blocked_source).unwrap();

    assert_eq!(fdb::dedupe_ids(&duplicates), 1);
    let saved = fdb::read_shard(&fdb::path_db(&new)).unwrap();
    let row = &saved[&url];
    assert_eq!(row.sizeName, "9 GB");
    assert_eq!(row.size, 9_663_676_416.0);
    assert_eq!((row.sid, row.pir), (9, 4));
    assert!(row.updateTime > stamp);
    assert_eq!(
        fdb::master_db().get(&new).unwrap().fileTime,
        crab_core::time::to_file_time_utc(&row.updateTime)
    );
    assert!(!fdb::master_db().contains_key(&old));
    assert_eq!(
        id_index::lookup("rutracker", 1).as_deref(),
        Some(new.as_str())
    );

    let row = &fdb::open_read(&replaced, false, false)[&second];
    assert_eq!((row.size, row.sid, row.pir), (0.0, 0, 0));
    let row = &fdb::open_read(&known, false, false)[&third];
    assert_eq!((row.sid, row.pir), (0, 0));
    let live = fdb::key_db("Live arrival", "");
    let row = &fdb::open_read(&live, false, false)[&fourth];
    assert_eq!(row.sizeName, "2 GB");
    assert!(!fdb::master_db().contains_key(&unseen));
    assert_eq!(
        id_index::lookup("rutracker", 4).as_deref(),
        Some(live.as_str())
    );

    let mut invalid = row.clone();
    invalid.name = "Rejected".into();
    invalid.magnet.clear();
    assert!(!fdb::upsert_partial(invalid, |_, _| {}));
    assert_eq!(
        fdb::open_read(&live, false, false)[&fourth].sizeName,
        "2 GB"
    );
    assert_eq!(
        id_index::lookup("rutracker", 4).as_deref(),
        Some(live.as_str())
    );
    assert_eq!(fdb::dedupe_ids(&duplicates), 0);

    // A failed maintenance callback cannot take the live map down or
    // prevent the next rebuild from running.
    let interrupted = std::panic::catch_unwind(|| {
        id_index::build_with(|_, _| panic!("interrupted scan"));
    });
    assert!(interrupted.is_err());
    assert!(id_index::is_ready());
    assert_eq!(
        id_index::lookup("rutracker", 4).as_deref(),
        Some(live.as_str())
    );
    assert_eq!(id_index::build(), (4, Vec::new()));

    failed_partial_removal_preserves_order();
    concurrent_renames_keep_one_complete_row();

    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

fn failed_partial_removal_preserves_order() {
    let (key, first) = seed(10, "Shared bucket", HASH, "5 GB", 2);
    let shard = fdb::open_write(&key).unwrap();
    let mut row = shard.snapshot()[&first].clone();
    let second = first.replace("?t=10", "?t=11");
    let third = first.replace("?t=10", "?t=12");
    for url in [&second, &third] {
        row.url.clone_from(url);
        shard.add_or_update(&row);
    }
    assert!(shard.save_now());
    let before = fdb::master_db().get(&key).unwrap().updateTime;
    let urls = [third.clone(), first.clone()];
    let blocked = format!("{}.tmp", fdb::path_db(&key));
    fs::create_dir(&blocked).unwrap();
    assert_eq!(fdb::remove_urls(&key, &urls), 0);
    assert_eq!(fdb::master_db().get(&key).unwrap().updateTime, before);
    let order: Vec<_> = shard.snapshot().into_keys().collect();
    assert_eq!(order, [first, second.clone(), third]);
    fs::remove_dir(blocked).unwrap();

    assert_eq!(fdb::remove_urls(&key, &urls), 2);
    assert!(fdb::master_db().get(&key).unwrap().updateTime > before);
    let persisted = fdb::read_shard(&fdb::path_db(&key)).unwrap();
    assert_eq!(persisted.into_keys().collect::<Vec<_>>(), [second]);
}

fn concurrent_renames_keep_one_complete_row() {
    let (key, url) = seed(90, "Starting name", HASH, "7 GB", 2);
    let mut partial = fdb::open_read(&key, false, false)[&url].clone();
    partial.sizeName.clear();
    partial.size = 0.0;
    partial.sid = 0;
    assert!(id_index::build().1.is_empty());

    let barrier = std::sync::Barrier::new(7);
    let mut keys = vec![key];
    std::thread::scope(|scope| {
        for i in 0..6 {
            let mut row = partial.clone();
            row.name = format!("Replacement {i}");
            row.originalname = row.name.clone();
            keys.push(fdb::key_db(&row.name, ""));
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                assert!(fdb::upsert_partial(row, |new, old| {
                    new.sizeName.clone_from(&old.sizeName);
                    new.sid = old.sid;
                }));
            });
        }
        barrier.wait();
        id_index::build();
    });

    keys.retain(|key| fdb::master_db().contains_key(key));
    assert_eq!(keys.len(), 1);
    let winner = id_index::lookup("rutracker", 90).unwrap();
    assert_eq!(winner.as_ref(), keys[0]);
    let stored = &fdb::read_shard(&fdb::path_db(&winner)).unwrap()[&url];
    assert_eq!((stored.sizeName.as_str(), stored.sid), ("7 GB", 9));
    assert!(id_index::build().1.is_empty());
}
