// SPDX-License-Identifier: AGPL-3.0-or-later

//! FileDB history, incremental sync and public search responses.
//! Each case runs in a separate process with its own empty working directory.
//! The HTTP checks call the local router directly. No trackers or live data are used.

use std::{env, fs, process::Command};

use chrono::{DateTime, TimeZone, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb::{self, id_index};
use crab_core::models::{PendingFirstSeen, TorrentDetails};
use crab_core::{time, util};
use crab_ops::sync::{build_torrents_page, fdb_key_items};

// FileDB and its ID index are process-wide. A new directory alone would leave
// the previous case's live ID map in memory and mask the startup races.
fn isolated(case: &str, body: fn()) {
    isolated_steps(case, &[body]);
}

fn isolated_steps(case: &str, steps: &[fn()]) {
    const CHILD: &str = "CRABINDEX_FIRST_SEEN_TEST_CHILD";
    const STEP: &str = "CRABINDEX_FIRST_SEEN_TEST_STEP";
    if env::var(CHILD).as_deref() == Ok(case) {
        let step: usize = env::var(STEP).unwrap().parse().unwrap();
        let cwd = env::current_dir().unwrap();
        assert!(cwd
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("crab-pr5-"));
        assert_eq!(cwd.join("Data").exists(), step > 0);
        let mut options = AppOptions::default();
        options.evercache.enable = false;
        options.logFdb = false;
        set_current(options);
        steps[step]();
        return;
    }

    let dir = env::temp_dir().join(format!("crab-pr5-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    for step in 0..steps.len() {
        let result = Command::new(env::current_exe().unwrap())
            .args(["--exact", case, "--nocapture"])
            .env(CHILD, case)
            .env(STEP, step.to_string())
            .current_dir(&dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        if !result.status.success() || !stdout.contains("1 passed") {
            fs::remove_dir_all(&dir).unwrap();
            panic!("{case}, step {step}\n{stdout}\n{stderr}");
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

fn date(year: i32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).unwrap()
}

fn row(id: i32, name: &str, hash: &str, year: i32) -> TorrentDetails {
    let url = format!("https://example.test/forum/viewtopic.php?t={id}");
    let mut t = TorrentDetails::new("rutracker", &["serial"], &url, name);
    t.name = name.to_owned();
    t.originalname = t.name.clone();
    t.magnet = format!("magnet:?xt=urn:btih:{}", hash.repeat(40));
    t.createTime = date(year);
    t.updateTime = date(2025);
    t.checkTime = t.updateTime;
    t._sn = util::search_name_or_empty(&t.name);
    t._so = util::search_name_or_empty(&t.originalname);
    t.sizeName = "1 GB".to_string();
    fdb::update_full_details(&mut t);
    t
}

fn key(t: &TorrentDetails) -> String {
    fdb::key_db(&t.name, &t.originalname)
}

fn legacy(t: &TorrentDetails) {
    let k = key(t);
    fdb::set_shard(&k, t.updateTime);
    let mut db = fdb::ShardMap::new();
    db.insert(t.url.clone(), t.clone());
    fdb::write_gz_json(&fdb::path_db(&k), &db);
}

fn stored(t: &TorrentDetails) -> TorrentDetails {
    fdb::open_read(&key(t), false, false)[&t.url].clone()
}

fn put(t: &TorrentDetails) -> TorrentDetails {
    assert_eq!(fdb::add_or_update_counted(std::slice::from_ref(t)), 1);
    stored(t)
}

#[test]
fn normal_first_import_and_replacement() {
    isolated("normal_first_import_and_replacement", || {
        let mut old = row(11, "Series", "1", 2021);
        legacy(&old);
        id_index::build();
        assert_eq!(put(&old).firstSeen, date(2021));
        old.magnet = row(11, "Series", "2", 2021).magnet;
        let new = put(&old);
        assert!(new.firstSeen > date(2025));
        assert_eq!(put(&old).firstSeen, new.firstSeen);
        let mut copy = row(22, "Series copy", "2", 2022);
        copy.firstSeen = date(2020);
        assert_eq!(put(&copy).firstSeen, new.firstSeen);
    });
}

#[test]
fn old_hash_reused_before_scan_finishes() {
    isolated("old_hash_reused_before_scan_finishes", || {
        let mut episode = row(11, "Ongoing show", "1", 2020);
        let duplicate = row(22, "Archive", "2", 2023);
        legacy(&episode);
        legacy(&duplicate);
        episode.magnet = duplicate.magnet.clone();
        let mut refreshed = false;
        id_index::build_with(|id, _| {
            if id == 22 {
                // The scanner already observed the old hash, but has not called finish().
                let new = put(&episode);
                assert!(time::is_min(&new.firstSeen));
                refreshed = true;
            }
        });
        assert!(refreshed && fdb::first_seen::seeded());
        assert_eq!(stored(&episode).firstSeen, date(2023));
        assert_eq!(put(&duplicate).firstSeen, date(2023));
    });
}

#[test]
fn old_hash_reused_before_scan_starts() {
    isolated("old_hash_reused_before_scan_starts", || {
        let mut episode = row(11, "Ongoing show", "1", 2020);
        let duplicate = row(22, "Archive", "2", 2023);
        legacy(&episode);
        legacy(&duplicate);
        episode.magnet = duplicate.magnet.clone();
        put(&episode);
        id_index::build();
        assert_eq!(stored(&episode).firstSeen, date(2023));
        assert_eq!(put(&duplicate).firstSeen, date(2023));
    });
}

#[test]
fn first_seen_only_update_reaches_incremental_sync() {
    isolated("first_seen_only_update_reaches_incremental_sync", || {
        let mut old = row(11, "Old copy", "1", 2021);
        old.ffprobe_tryingdata = 5;
        let later = row(22, "Later copy", "1", 2024);
        legacy(&old);
        legacy(&later);
        id_index::build();
        let cursor = time::to_file_time_utc(&date(2025));
        let before = stored(&old);
        let items = fdb_key_items(&key(&old));
        assert_eq!(items[0]["value"][&old.url]["firstSeenPending"], "remote");
        let after = put(&old);
        assert_eq!(before.first_seen_or_created(), date(2021));
        assert_eq!(after.first_seen_or_created(), date(2024));
        let page = build_torrents_page(&fdb::master_db_snapshot(), cursor, cursor, false);
        assert_eq!(after.ffprobe_tryingdata, 5);
        assert_eq!(page.countread, 1);
        assert!(page.collections.iter().any(|c| c
            .Value
            .torrents
            .get(&old.url)
            .is_some_and(|r| r.firstSeen == date(2024))));
    });
}

#[test]
fn restored_shards_seed_from_their_stored_first_seen() {
    isolated("restored_shards_seed_from_their_stored_first_seen", || {
        let mut source = row(11, "Show", "1", 2018);
        source.firstSeen = date(2024);
        legacy(&source);
        legacy(&row(22, "Later estimate", "1", 2025));
        id_index::build();
        let another = put(&row(33, "Another copy", "1", 2020));
        assert_eq!(another.firstSeen, date(2024));
        assert_eq!(stored(&source).firstSeen, another.firstSeen);
    });
}

#[test]
fn equivalent_escaped_xt_preserves_date() {
    isolated("equivalent_escaped_xt_preserves_date", || {
        let mut topic = row(11, "Zerella", "1", 2020);
        put(&topic);
        topic.magnet = row(11, "Zerella", "2", 2020).magnet;
        let new_episode = put(&topic);
        topic.magnet = topic.magnet.replace("urn:btih:", "urn%3Abtih%3A");
        assert_eq!(
            util::magnet_xt_hash(&topic.magnet),
            util::magnet_xt_hash(&new_episode.magnet)
        );
        let same = put(&topic);
        assert_eq!(
            same.first_seen_or_created(),
            new_episode.first_seen_or_created()
        );
        run_api_check("Zerella", new_episode.firstSeen);
    });
}

#[test]
fn display_name_alone_does_not_change_date() {
    isolated("display_name_alone_does_not_change_date", || {
        let mut topic = row(11, "Series", "1", 2020);
        let before = put(&topic);
        topic.magnet = format!(
            "magnet:?dn=urn:btih:{}&xt=urn:btih:{}",
            "2".repeat(40),
            "1".repeat(40)
        );
        assert_eq!(
            util::magnet_xt_hash(&before.magnet),
            util::magnet_xt_hash(&topic.magnet)
        );
        let after = put(&topic);
        assert_eq!(before.firstSeen, after.firstSeen);
    });
}

#[test]
fn write_failure_should_not_lose_the_date_of_a_new_episode() {
    isolated(
        "write_failure_should_not_lose_the_date_of_a_new_episode",
        || {
            let mut topic = row(11, "Series", "1", 2020);
            put(&topic);
            topic.magnet = row(11, "Series", "2", 2020).magnet;
            let path = "Data/firstseen/222";
            std::fs::create_dir(path).unwrap();
            let failed = put(&topic);
            let Some(PendingFirstSeen::Date(observed)) = failed.firstSeenPending else {
                panic!("missing retry timestamp");
            };
            assert!(time::is_min(&failed.firstSeen));
            std::fs::remove_dir(path).unwrap();
            let after_retry = put(&topic);
            assert_eq!(after_retry.firstSeen.timestamp(), i64::from(observed));
            assert!(after_retry.firstSeenPending.is_none());
            assert!(after_retry.firstSeen > date(2025));
        },
    );
}

fn restart_with_legacy_row(t: &TorrentDetails) {
    let mut seeder = fdb::first_seen::Seeder::default();
    seeder.add(&t.magnet, &t.firstSeen);
    assert_eq!(seeder.finish(), 1);
    legacy(t);
    assert!(fdb::first_seen::seeded());
    assert!(id_index::lookup("rutracker", 11).is_none());
}

#[test]
fn rename_and_rehash_after_a_restart() {
    isolated("rename_and_rehash_after_a_restart", || {
        let mut old = row(11, "Show old name", "1", 2020);
        old.firstSeen = date(2020);
        restart_with_legacy_row(&old);
        let mut new = row(11, "Show new name", "2", 2020);
        new.updateTime = time::now();
        let during = put(&new);
        assert!(time::is_min(&during.firstSeen));
        let (_, duplicates) = id_index::build();
        assert_eq!(fdb::dedupe_ids(&duplicates), 1);
        let after = put(&new);
        assert!(!fdb::open_read(&key(&old), false, false).contains_key(&old.url));
        assert!(after.firstSeen > date(2025));
    });
}

#[test]
fn rename_and_rehash_after_index_is_ready() {
    isolated("rename_and_rehash_after_index_is_ready", || {
        let mut old = row(11, "Show old name", "1", 2020);
        old.firstSeen = date(2020);
        restart_with_legacy_row(&old);
        id_index::build();
        let mut new = row(11, "Show new name", "2", 2020);
        new.updateTime = time::now();
        assert!(put(&new).firstSeen > date(2025));
    });
}

async fn get(uri: &str) -> String {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = crab_search::router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn run_api_check(name: &str, expected: DateTime<Utc>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(verify_api(name, expected));
}

async fn verify_api(name: &str, expected: DateTime<Utc>) {
    let mut dates = Vec::new();
    for prefix in [
        "/torznab/api?t=tvsearch",
        "/torznab/api?t=moviesearch",
        "/api/v1/indexer/1/newznab?t=search",
    ] {
        let response = get(&format!("{prefix}&q={name}")).await;
        let result = response
            .split("<pubDate>")
            .nth(1)
            .and_then(|v| v.split("</pubDate>").next());
        if let Some(value) = result {
            dates.push(DateTime::parse_from_rfc2822(value).unwrap().timestamp());
        }
    }
    let jackett: serde_json::Value =
        serde_json::from_str(&get(&format!("/api/v2.0/indexers/all/results?query={name}")).await)
            .unwrap();
    let native: serde_json::Value =
        serde_json::from_str(&get(&format!("/api/v1.0/torrents?search={name}&sort=create")).await)
            .unwrap();
    let jackett_date = &jackett["Results"][0]["PublishDate"];
    let native_date = &native[0]["createTime"];
    assert_eq!(dates.len(), 3, "missing Torznab pubDate");
    for value in [jackett_date, native_date] {
        dates.push(
            DateTime::parse_from_rfc3339(value.as_str().unwrap())
                .unwrap()
                .timestamp(),
        );
    }
    assert!(dates.iter().all(|d| *d == expected.timestamp()));
}

#[test]
fn replacement_propagates_through_api() {
    isolated("replacement_propagates_through_api", || {
        let mut t = row(11, "Zerella", "1", 2021);
        put(&t);
        t.magnet = row(11, "Zerella", "2", 2021).magnet;
        let replaced = put(&t);
        assert!(replaced.firstSeen > date(2025));
        run_api_check("Zerella", replaced.firstSeen);
    });
}

#[test]
fn restart_window_wrong_date_visible_in_search_api() {
    isolated("restart_window_wrong_date_visible_in_search_api", || {
        let mut old = row(11, "Zerella", "1", 2021);
        let other = row(22, "Zardel", "2", 2023);
        legacy(&old);
        legacy(&other);
        old.magnet = other.magnet.clone();
        put(&old);
        id_index::build();
        put(&other);
        run_api_check("Zardel", date(2023));
    });
}

#[test]
fn new_synced_hash_keeps_remote_date() {
    isolated("new_synced_hash_keeps_remote_date", || {
        let mut incoming = row(11, "Remote copy", "a", 2018);
        incoming.firstSeen = date(2024);
        let full = put(&incoming);
        assert_eq!(full.firstSeen, date(2024));
        let copy = row(22, "Local copy", "a", 2019);
        assert_eq!(put(&copy).firstSeen, date(2024));
        let page = build_torrents_page(&fdb::master_db_snapshot(), -1, -1, false);
        assert_eq!(page.countread, 2);
        for col in &page.collections {
            for remote in col.Value.torrents.values() {
                assert_eq!(remote.firstSeen, date(2024));
            }
        }
    });
}

#[test]
fn native_api_sorts_and_returns_integer_byte_counts() {
    isolated("native_api_sorts_and_returns_integer_byte_counts", || {
        let mut unknown = row(11, "Zerella", "1", 2021);
        unknown.sizeName.clear();
        put(&unknown);
        let mut large = row(22, "Zerella", "2", 2020);
        large.sizeName = "9.6 GB".into();
        large.firstSeen = date(2024);
        put(&large);

        // Historical FileDB snapshots can contain fractional bytes from older clients.
        let mut fractional = row(33, "Zerella archive", "3", 2019);
        fractional.sizeName = "8.1 GB".into();
        fractional.size = 8_697_308_774.4;
        legacy(&fractional);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let body = runtime.block_on(get("/api/v1.0/torrents?search=Zerella&sort=size"));
        let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["size"].as_i64(), Some(10_307_921_510));
        assert_eq!(rows[1]["size"].as_i64(), Some(8_697_308_774));
        assert_eq!(rows[2]["size"].as_i64(), Some(0));
        assert_eq!(rows[0]["url"], large.url);
        assert_eq!(rows[1]["url"], fractional.url);
        assert_eq!(rows[2]["url"], unknown.url);
        assert_eq!(stored(&fractional).size, fractional.size);

        let body = runtime.block_on(get("/api/v1.0/torrents?search=Zerella&sort=create"));
        let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(rows[0]["url"], large.url);
        assert_eq!(rows[1]["url"], unknown.url);
        assert_eq!(rows[2]["url"], fractional.url);
    });
}

#[test]
fn interrupted_upgrade_restores_pending_replacements_from_disk() {
    isolated_steps(
        "interrupted_upgrade_restores_pending_replacements_from_disk",
        &[
            || {
                let mut episode = row(11, "Zerella", "1", 2021);
                legacy(&episode);
                legacy(&row(22, "Archive", "2", 2023));
                episode.magnet = row(11, "Zerella", "2", 2021).magnet;
                assert!(put(&episode).firstSeenPending.is_some());
                fdb::save_changes_to_file();
                assert!(!fdb::first_seen::seeded());
            },
            || {
                let episode = row(11, "Zerella", "2", 2021);
                assert!(stored(&episode).firstSeenPending.is_some());
                id_index::build();
                let confirmed = stored(&episode);
                assert_eq!(confirmed.firstSeen, date(2023));
                assert!(confirmed.firstSeenPending.is_none());
                run_api_check("Zerella", date(2023));
            },
        ],
    );
}

#[test]
fn tracker_redate_preserves_the_original_hash_during_upgrade() {
    isolated(
        "tracker_redate_preserves_the_original_hash_during_upgrade",
        || {
            let old = row(11, "Series", "1", 2020);
            legacy(&old);
            let new = row(11, "Series", "2", 2024);
            put(&new);
            id_index::build();
            assert_eq!(stored(&new).firstSeen, date(2024));
            let archive = row(22, "Original", "1", 2018);
            assert_eq!(put(&archive).firstSeen, date(2020));
        },
    );
}

#[test]
fn failed_confirmation_of_a_rename_preserves_the_observation() {
    isolated(
        "failed_confirmation_of_a_rename_preserves_the_observation",
        || {
            let mut old = row(11, "Old name", "1", 2020);
            old.firstSeen = date(2020);
            restart_with_legacy_row(&old);
            let mut new = row(11, "New name", "2", 2020);
            new.updateTime = time::now();
            let during = put(&new);
            let Some(PendingFirstSeen::Topic(observed)) = during.firstSeenPending else {
                panic!("expected an unresolved rename");
            };
            let (_, duplicates) = id_index::build();
            fs::create_dir("Data/firstseen/222").unwrap();
            fdb::dedupe_ids(&duplicates);
            fs::remove_dir("Data/firstseen/222").unwrap();
            let (_, duplicates) = id_index::build();
            fdb::dedupe_ids(&duplicates);
            assert_eq!(stored(&new).firstSeen.timestamp(), i64::from(observed));
            assert!(!fdb::open_read(&key(&old), false, false).contains_key(&old.url));
        },
    );
}

#[test]
fn pending_dates_are_not_published_as_authoritative_sync_dates() {
    isolated(
        "pending_dates_are_not_published_as_authoritative_sync_dates",
        || {
            let mut episode = row(11, "Series", "1", 2020);
            legacy(&episode);
            legacy(&row(22, "Archive", "2", 2023));
            episode.magnet = row(11, "Series", "2", 2020).magnet;
            let pending = put(&episode);
            let cursor = time::to_file_time_utc(&pending.updateTime);
            let page = build_torrents_page(&fdb::master_db_snapshot(), -1, -1, false);
            let wire = page
                .collections
                .iter()
                .find_map(|col| col.Value.torrents.get(&episode.url))
                .unwrap();
            assert_eq!(wire.firstSeenPending, Some(PendingFirstSeen::Remote));
            assert!(time::is_min(&wire.firstSeen));
            let items = fdb_key_items(&key(&episode));
            assert_eq!(
                items[0]["value"][&episode.url]["firstSeenPending"],
                "remote"
            );
            id_index::build();
            let page = build_torrents_page(&fdb::master_db_snapshot(), cursor, cursor, false);
            assert_eq!(page.countread, 1);
            let confirmed = &page.collections[0].Value.torrents[&episode.url];
            assert_eq!(confirmed.firstSeen, date(2023));
            assert!(confirmed.firstSeenPending.is_none());
        },
    );
}

#[test]
fn a_peer_waits_for_confirmation_across_a_restart() {
    isolated_steps(
        "a_peer_waits_for_confirmation_across_a_restart",
        &[
            || {
                let mut remote = row(11, "Series", "2", 2020);
                remote.firstSeenPending = Some(PendingFirstSeen::Remote);
                let unconfirmed = put(&remote);
                assert!(time::is_min(&unconfirmed.firstSeen));
                fdb::save_changes_to_file();
            },
            || {
                id_index::build();
                let mut remote = row(11, "Series", "2", 2020);
                remote.firstSeen = date(2023);
                let confirmed = put(&remote);
                assert_eq!(confirmed.firstSeen, date(2023));
                assert!(confirmed.firstSeenPending.is_none());
                let copy = row(22, "Other source", "2", 2018);
                assert_eq!(put(&copy).firstSeen, date(2023));
            },
        ],
    );
}

#[test]
fn failed_batch_commit_keeps_the_shard_and_sync_cursor_for_retry() {
    isolated(
        "failed_batch_commit_keeps_the_shard_and_sync_cursor_for_retry",
        || {
            legacy(&row(10, "Archive", "1", 2021));
            let one = row(11, "Series", "2", 2020);
            let two = row(22, "Series", "3", 2022);
            let key = key(&one);
            assert_eq!(fdb::add_or_update_counted(&[one.clone(), two.clone()]), 2);
            let cursor = fdb::MASTER_DB.get(&key).unwrap().fileTime;

            let blocked = format!("{}.tmp", fdb::path_db(&key));
            fs::create_dir(&blocked).unwrap();
            id_index::build();
            assert_eq!(fdb::MASTER_DB.get(&key).unwrap().fileTime, cursor);
            for topic in [&one, &two] {
                assert!(stored(topic).firstSeenPending.is_some());
            }

            fs::remove_dir(blocked).unwrap();
            id_index::build();
            let page = build_torrents_page(&fdb::master_db_snapshot(), cursor, cursor, false);
            assert_eq!(page.countread, 2);
            for topic in [&one, &two] {
                let saved = stored(topic);
                assert_eq!(saved.firstSeen, topic.createTime);
                assert!(saved.firstSeenPending.is_none());
                assert_eq!(
                    page.collections[0].Value.torrents[&topic.url].firstSeen,
                    saved.firstSeen
                );
            }
        },
    );
}

#[test]
fn incomplete_seed_never_promotes_a_provisional_date() {
    isolated("incomplete_seed_never_promotes_a_provisional_date", || {
        let mut episode = row(11, "Series", "1", 2020);
        legacy(&episode);
        legacy(&row(22, "Archive", "2", 2023));
        episode.magnet = row(11, "Series", "2", 2020).magnet;
        put(&episode);
        fs::create_dir_all("Data/firstseen/222").unwrap();
        id_index::build();
        assert!(!fdb::first_seen::seeded());
        fs::remove_dir("Data/firstseen/222").unwrap();
        assert!(time::is_min(&put(&episode).firstSeen));
        id_index::build();
        assert!(fdb::first_seen::seeded());
        assert_eq!(stored(&episode).firstSeen, date(2023));
    });
}
