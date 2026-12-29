// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::{http::StatusCode, routing::get, Router};
use chrono::{TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_trackers_b::rutracker::{self, SizeBackfill};
use std::fs;

const QUEUE: &str = "Data/temp/rutracker_sizes.json";

fn key(id: i32) -> String {
    format!("local{id}:local{id}")
}

fn topic(id: i32) -> String {
    format!("https://old.example/forum/viewtopic.php?t={id}")
}

fn insert(id: i32, sources: &[(f64, &str, &str)]) {
    let name = format!("Local {id}");
    let mut row = TorrentDetails::new("rutracker", &["movie"], topic(id), &name);
    row.magnet = format!("magnet:?xt=urn:btih:{id:040x}");
    row.name = name;
    row.sid = 3;
    row.pir = 2;
    row.updateTime = Utc::now() - TimeDelta::days(1);
    row.checkTime = row.updateTime;
    let mut shard = fdb::ShardMap::new();
    shard.insert(row.url.clone(), row.clone());
    for (n, &(bytes, label, magnet)) in sources.iter().enumerate() {
        let url = format!("https://mirror.example/item/{id}-{n}");
        let mut other = TorrentDetails::new("other", &["movie"], &url, "Same title");
        other.size = bytes;
        other.sizeName = label.to_owned();
        other.magnet = magnet.to_owned();
        other.sid = 999;
        other.pir = 888;
        shard.insert(url, other);
    }
    fdb::write_gz_json(&fdb::path_db(&key(id)), &shard);
    fdb::set_shard(&key(id), row.updateTime);
}

fn load(id: i32) -> TorrentDetails {
    fdb::read_shard(&fdb::path_db(&key(id))).unwrap()[&topic(id)].clone()
}

fn other_bucket(id: i32, hash: i32, size: i64) -> String {
    let url = format!("https://example.test/torrent/{id}/another-name");
    let mut row = TorrentDetails::new("rutor", &["movie"], &url, "Another title");
    row.magnet = format!("magnet:?xt=urn:btih:{hash:040X}");
    row.size = size as f64;
    row.sizeName = format!("{size} B");
    row.sid = 100;
    row.pir = 200;
    let mut shard = fdb::ShardMap::new();
    shard.insert(url, row);
    let key = format!("another{id}:another{id}");
    fdb::write_gz_json(&fdb::path_db(&key), &shard);
    fdb::set_shard(&key, Utc::now());
    key
}

fn tickets() -> Vec<i32> {
    let q: serde_json::Value = serde_json::from_slice(&fs::read(QUEUE).unwrap()).unwrap();
    let mut ids: Vec<_> = q["items"]
        .as_object()
        .unwrap()
        .keys()
        .map(|id| id.parse().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn local_recovery_works_during_outages_and_requires_a_durable_exact_revision() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("rt-local-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let app = Router::new().route("/feed/:file", get(|| async { StatusCode::BAD_GATEWAY }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = AppOptions::default();
    config.Rutracker.feedUrl = Some(format!("{address}/feed"));
    config.Rutracker.alias = Some(address);
    config.Rutracker.reqMinute = -1;
    config.flaresolverr.enable = false;
    config.logParsers = false;
    set_current(config);

    let magnet = |id: i32| format!("magnet:?xt=urn:btih:{id:040X}");
    insert(10, &[(1024.0, "1 KB", &magnet(10))]);
    insert(11, &[(1024.0, "1 KB", &magnet(991))]);
    insert(12, &[(512.0, "", &magnet(12)), (256.0, "", &magnet(12))]);
    insert(13, &[(2345.0, "", &magnet(13))]);
    insert(
        14,
        &[(42.0, "", &format!("magnet:?dn=urn:btih:{:040x}", 14))],
    );
    insert(15, &[(144.0, "", &magnet(15))]);
    insert(
        16,
        &[(
            321.0,
            "",
            &format!("{}&xt=urn:btih:{:040x}", magnet(16), 17),
        )],
    );
    insert(17, &[(123.0, "", &magnet(17))]);
    insert(18, &[(123.0, "", &magnet(18))]);
    let original_row = load(10);
    let blocked = format!("{}.tmp", fdb::path_db(&key(13)));
    fs::create_dir(&blocked).unwrap();
    let mut backfill = SizeBackfill::default();
    let (_, duplicates) = fdb::id_index::build_with(|id, row| backfill.observe(id, row));
    backfill.publish(&duplicates);

    // Replacing a topic between the backfill and the next parse must not
    // attach a previous revision's size to the new magnet.
    let shard = fdb::open_write(&key(15)).unwrap();
    shard.modify(|rows| {
        rows[&topic(15)].magnet = magnet(16);
        true
    });
    drop(shard);
    let mismatch = fdb::open_write(&key(17)).unwrap();
    mismatch.modify(|rows| {
        rows[&topic(17)].url = topic(1700);
        true
    });
    drop(mismatch);
    let completed = fdb::open_write(&key(18)).unwrap();
    completed.modify(|rows| {
        rows[&topic(18)].size = 456.0;
        true
    });
    drop(completed);

    assert!(rutracker::parse(0, None, 0).await.contains("False"));
    assert_eq!(tickets(), [11, 12, 13, 14, 15, 16, 17]);
    let row = load(10);
    assert_eq!((row.size, row.sizeName.as_str()), (1024.0, "1 KB"));
    assert_eq!((row.sid, row.pir), (3, 2));
    assert_eq!(row.magnet, original_row.magnet);
    assert_eq!(row.checkTime, original_row.checkTime);
    assert!(row.updateTime > original_row.updateTime);
    assert!(fdb::master_db().get(&key(10)).unwrap().updateTime > original_row.updateTime);
    assert_eq!(load(18).size, 456.0);
    for id in 11..=17 {
        assert_eq!(load(id).size, 0.0);
    }
    fs::remove_dir(&blocked).unwrap();
    assert!(rutracker::parse(0, None, 0).await.contains("False"));
    assert_eq!(tickets(), [11, 12, 14, 15, 16, 17]);
    let recovered = load(13);
    assert_eq!(
        (recovered.size, recovered.sizeName.as_str()),
        (2345.0, "2345 B")
    );

    // The ordinary ID scan can also find copies with unrelated titles.
    // An ambiguous match, or a source revised after the scan, must not win.
    other_bucket(111, 11, 8096);
    other_bucket(112, 12, 256);
    let revised = other_bucket(114, 14, 2048);
    other_bucket(116, 16, 8000);
    other_bucket(216, 16, 9000);
    let settings = &crab_core::conf().Rutracker;
    assert_eq!(rutracker::sizes_pending(settings), 6);
    let mut changed = settings.clone();
    changed.alias = Some("https://different.test".into());
    assert_eq!(rutracker::sizes_pending(&changed), 0);
    let mut backfill = SizeBackfill::for_queue(settings);
    let (_, duplicates) = fdb::id_index::build_with(|id, row| backfill.observe(id, row));
    backfill.publish(&duplicates);
    fdb::open_write(&revised).unwrap().modify(|rows| {
        rows.values_mut().next().unwrap().magnet = magnet(9999);
        true
    });
    let blocked = format!("{}.tmp", fdb::path_db(&key(11)));
    fs::create_dir(&blocked).unwrap();
    assert!(rutracker::parse(0, None, 0).await.contains("False"));
    assert_eq!(load(11).size, 0.0);
    fs::remove_dir(&blocked).unwrap();
    assert!(rutracker::parse(0, None, 0).await.contains("False"));
    let row = load(11);
    assert_eq!((row.size, row.sizeName.as_str()), (8096.0, "8096 B"));
    assert_eq!((row.sid, row.pir), (3, 2));
    assert_eq!(row.url, topic(11));
    for id in [12, 14, 15, 16, 17] {
        assert_eq!(load(id).size, 0.0);
    }
    assert_eq!(tickets(), [12, 14, 15, 16, 17]);
    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
