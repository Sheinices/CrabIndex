// SPDX-License-Identifier: AGPL-3.0-or-later

use chrono::{Duration, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb::{self, id_index};
use crab_core::models::TorrentDetails;
use std::fs;

fn topic(id: i32, name: &str, days: i64) -> TorrentDetails {
    let url = format!("https://example.test/forum/viewtopic.php?t={id}");
    let mut row = TorrentDetails::new("rutracker", &["sport"], &url, name);
    row.name = name.to_owned();
    row.originalname = row.name.clone();
    row.magnet = format!("magnet:?xt=urn:btih:{id:040x}");
    row.updateTime = Utc::now() - Duration::days(days);
    row.sizeName = "1 GB".into();
    fdb::update_full_details(&mut row);
    row
}

fn store(rows: &[TorrentDetails], active: bool) -> String {
    let first = &rows[0];
    let key = fdb::key_db(&first.name, &first.originalname);
    let mut shard = fdb::ShardMap::new();
    for row in rows {
        shard.insert(row.url.clone(), row.clone());
    }
    fdb::write_gz_json(&fdb::path_db(&key), &shard);
    if active {
        fdb::set_shard(&key, first.updateTime);
    }
    key
}

#[test]
fn writing_into_an_unlisted_file_reconciles_its_other_ids() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-reactivation-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let mut options = AppOptions::default();
    options.evercache.enable = false;
    options.logFdb = false;
    set_current(options);

    // The scan has already taken its masterDb snapshot, but has not yet
    // indexed the active copy. No second rebuild should be necessary.
    let live = topic(10, "Renamed", 2);
    let current = store(std::slice::from_ref(&live), true);
    let stale = topic(10, "Previous", 90);
    let revived = store(&[stale, topic(11, "Previous", 60)], false);
    let incoming = topic(12, "Previous", 0);
    assert!(!fdb::master_db().contains_key(&revived));
    let (_, duplicates) = id_index::build_with(|id, _| {
        if id == 10 {
            fdb::add_or_update(std::slice::from_ref(&incoming));
        }
    });
    fdb::dedupe_ids(&duplicates);
    assert_eq!(
        id_index::lookup("rutracker", 10).as_deref(),
        Some(current.as_str())
    );
    let rows = fdb::read_shard(&fdb::path_db(&revived)).unwrap();
    assert!(!rows.contains_key(&live.url));
    assert_eq!(rows.len(), 2);
    for id in [11, 12] {
        assert_eq!(
            id_index::lookup("rutracker", id).as_deref(),
            Some(revived.as_str())
        );
    }

    after_publication();
    failed_activation();
    prune_last_row();
    maintenance_unregisters_only_durable_empty_shards();
    concurrent_reactivations();
    migration_during_rebuild();
    assert!(id_index::build().1.is_empty());
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

fn after_publication() {
    let mut live = topic(20, "Active", 2);
    live.sizeName.clear();
    live.size = 0.0;
    let current = store(std::slice::from_ref(&live), true);
    let mut donor = topic(20, "Legacy", 90);
    donor.sid = 9;
    let mut newer = topic(23, "Active replacement", 1);
    newer.size = 0.0;
    newer.sizeName.clear();
    newer.magnet = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
    let replacement = store(std::slice::from_ref(&newer), true);
    let mut unrelated = topic(21, "Legacy", 60);
    unrelated.trackerName = "nnmclub".into();
    let revived = store(&[donor, unrelated.clone(), topic(23, "Legacy", 80)], false);
    assert!(id_index::build().1.is_empty());

    // A cached read or a rejected write must not make the file visible.
    let held = fdb::open_write(&revived).unwrap();
    assert!(!held
        .update_metadata("rutracker", &live.url, |_| true)
        .unwrap());
    fdb::update_torrent_ffprobe_info(&revived, &live.magnet, 3, None);
    assert_eq!(held.snapshot()[&live.url].ffprobe_tryingdata, 0);
    let mut rejected = topic(22, "Legacy", 0);
    rejected.magnet.clear();
    assert!(!fdb::upsert_partial(rejected, |_, _| {}));
    assert!(!fdb::master_db().contains_key(&revived));
    assert_eq!(id_index::lookup("nnmclub", 21), None);

    let incoming = topic(22, "Legacy", 0);
    assert!(fdb::upsert_partial(incoming.clone(), |_, _| {}));
    assert_eq!(
        id_index::lookup("rutracker", 20).as_deref(),
        Some(current.as_str())
    );
    let saved = fdb::read_shard(&fdb::path_db(&current)).unwrap();
    assert_eq!(saved[&live.url].sizeName, "1 GB");
    assert_eq!(saved[&live.url].sid, 9);
    let saved = fdb::read_shard(&fdb::path_db(&replacement)).unwrap();
    assert_eq!(saved[&newer.url].magnet, newer.magnet);
    assert_eq!(saved[&newer.url].size, 0.0);
    assert_eq!(
        id_index::lookup("nnmclub", 21).as_deref(),
        Some(revived.as_str())
    );
    assert_eq!(id_index::lookup("rutracker", 21), None);
    let rows = held.snapshot();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains_key(&unrelated.url));
    assert!(rows.contains_key(&incoming.url));
    drop(held);
    assert!(!fdb::read_shard(&fdb::path_db(&revived))
        .unwrap()
        .contains_key(&live.url));
}

fn failed_activation() {
    let old = topic(30, "Dormant", 90);
    let key = store(std::slice::from_ref(&old), false);
    let path = fdb::path_db(&key);
    let before = fs::read(&path).unwrap();
    let blocked = format!("{path}.tmp");
    let incoming = topic(31, "Dormant", 0);
    let held = fdb::open_write(&key).unwrap();
    fs::create_dir(&blocked).unwrap();
    assert!(!fdb::upsert_partial(incoming.clone(), |_, _| {}));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(held.len(), 1);
    assert!(held.snapshot().contains_key(&old.url));
    assert!(!fdb::master_db().contains_key(&key));
    assert_eq!(id_index::lookup("rutracker", 30), None);
    assert_eq!(id_index::lookup("rutracker", 31), None);
    fs::remove_dir(&blocked).unwrap();
    assert!(fdb::upsert_partial(incoming, |_, _| {}));
    assert_eq!(held.len(), 2);
    assert_eq!(fdb::read_shard(&path).unwrap().len(), 2);
}

fn prune_last_row() {
    let old = topic(40, "Pruned", 90);
    let key = store(std::slice::from_ref(&old), true);
    let blocked = format!("{}.tmp", fdb::path_db(&key));
    fs::create_dir(&blocked).unwrap();
    assert_eq!(fdb::retain_rows(&key, |_| false), 0);
    assert!(fdb::master_db().contains_key(&key));
    assert!(fdb::open_read(&key, false, false).contains_key(&old.url));
    fs::remove_dir(&blocked).unwrap();
    assert_eq!(fdb::retain_rows(&key, |_| false), 1);
    assert!(!fdb::master_db().contains_key(&key));
    assert!(fdb::read_shard(&fdb::path_db(&key)).unwrap().is_empty());
    fdb::add_or_update(&[topic(41, "Pruned", 0)]);
    let rows = fdb::open_read(&key, false, false);
    assert!(!rows.contains_key(&old.url));
    assert_eq!(rows.len(), 1);
}

fn maintenance_unregisters_only_durable_empty_shards() {
    let old = topic(44, "Retired", 20);
    let key = store(std::slice::from_ref(&old), true);
    let path = fdb::path_db(&key);
    let blocked = format!("{path}.tmp");
    let shard = fdb::open_write(&key).unwrap();
    let clear = || {
        shard.modify(|rows| {
            rows.clear();
            true
        });
    };

    clear();
    fs::create_dir(&blocked).unwrap();
    assert!(!shard.unregister_if_empty());
    assert!(fdb::master_db().contains_key(&key));
    assert!(fdb::read_shard(&path).unwrap().contains_key(&old.url));
    fs::remove_dir(&blocked).unwrap();

    // A second handle may refill the source before the migration completes.
    let fresh = topic(45, "Retired", 0);
    fdb::open_write(&key).unwrap().add_or_update(&fresh);
    assert!(!shard.unregister_if_empty());
    assert!(fdb::master_db().contains_key(&key));
    assert!(shard.snapshot().contains_key(&fresh.url));

    clear();
    assert!(shard.unregister_if_empty());
    assert!(!shard.unregister_if_empty());
    assert!(!fdb::master_db().contains_key(&key));
    assert!(fdb::read_shard(&path).unwrap().is_empty());
}

fn concurrent_reactivations() {
    // Each writer activates an old copy of the other writer's ID. Cleanup
    // must not run while either writer still holds its own ID lock.
    let left = store(&[topic(51, "Left", 90)], false);
    let right = store(&[topic(50, "Right", 90)], false);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for row in [topic(50, "Left", 0), topic(51, "Right", 0)] {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                assert!(fdb::upsert_partial(row, |_, _| {}));
            });
        }
    });
    for (id, key) in [(50, left), (51, right)] {
        assert_eq!(
            id_index::lookup("rutracker", id).as_deref(),
            Some(key.as_str())
        );
        let rows = fdb::read_shard(&fdb::path_db(&key)).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows.contains_key(&topic(id, "Test", 0).url));
    }
}

fn migration_during_rebuild() {
    let old = topic(60, "Imported", 90);
    let key = store(std::slice::from_ref(&old), true);
    assert!(id_index::build().1.is_empty());
    fdb::remove_key_from_master_db(&key);

    // The published index still points here, but the new snapshot excludes
    // this file. Importing an old row must advance the shard's sync cursor.
    let arrival = topic(61, "Imported", 30);
    let (_, duplicates) = id_index::build_with(|id, _| {
        if id == 10 {
            assert!(fdb::migrate_torrent_to_new_key(&arrival, &key));
        }
    });
    assert!(duplicates.is_empty());
    assert!(fdb::master_db().get(&key).unwrap().updateTime > arrival.updateTime);
    for id in [60, 61] {
        assert_eq!(
            id_index::lookup("rutracker", id).as_deref(),
            Some(key.as_str())
        );
    }
    let saved = fdb::read_shard(&fdb::path_db(&key)).unwrap();
    assert_eq!(
        saved[&old.url].updateTime.timestamp(),
        old.updateTime.timestamp()
    );
}
