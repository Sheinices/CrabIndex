// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

mod common;

use chrono::Utc;
use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_ops::maintenance;
use serde_json::{json, Value};
use std::fs;
use tokio_util::sync::CancellationToken;

fn run(mode: &str) -> Value {
    let ct = CancellationToken::new();
    assert!(maintenance::run(mode, 2, true, &ct, false).unwrap());
    maintenance::status()["last"].clone()
}

#[test]
fn maintenance_preserves_unindexed_files_and_reports_their_actual_contents() {
    common::enter_temp_cwd("unindexed");
    let empty = fdb::path_db("empty:empty");
    let unique = fdb::path_db("unique:unique");
    let nulls = fdb::path_db("null:null");
    let corrupt = fdb::path_db("corrupt:corrupt");
    let trailing = fdb::path_db("trailing:trailing");
    let partial = format!("{unique}.tmp");
    fdb::write_gz_json(&empty, &json!({}));
    fdb::write_gz_json(&unique, &json!({"u": {"title": "Keep me"}}));
    fdb::write_gz_json(&nulls, &json!({"u": null}));
    let gzip = fs::read(&empty).unwrap();
    fs::write(&corrupt, &gzip[..gzip.len() - 3]).unwrap();
    fs::write(&trailing, [gzip, fs::read(&unique).unwrap()].concat()).unwrap();
    fs::write(&partial, b"being written").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".", "Data/fdb/loop").unwrap();
        let link = fdb::path_db("link:link");
        std::os::unix::fs::symlink(fs::canonicalize(&unique).unwrap(), link).unwrap();
    }
    let missing = "missing:missing";
    fdb::set_shard(missing, Utc::now());
    let saved = [empty, unique, nulls, corrupt, trailing, partial].map(|path| {
        let contents = fs::read(&path).unwrap();
        (path, contents)
    });

    for mode in ["report", "safe", "full"] {
        let report = run(mode);
        let files = &report["issues"]["orphanShardFiles"];
        assert_eq!(files["count"], 5);
        assert_eq!(files["sample"].as_array().unwrap().len(), 2);
        assert_eq!(files["directoryErrors"], 0);
        assert_eq!(
            files["byContent"],
            json!({"empty": 1, "nonEmpty": 2, "trailingData": 1, "unreadable": 1})
        );
        assert_eq!(report["fixed"]["orphansDeleted"], 0);
        assert_eq!(
            report["fixed"]["missingShardKeysRemoved"],
            i64::from(mode == "full")
        );
        assert_eq!(fdb::master_db().contains_key(missing), mode != "full");
        assert!(!fdb::master_db().contains_key("unique:unique"));
        for (path, contents) in &saved {
            assert_eq!(fs::read(path).unwrap(), *contents, "{mode}: {path}");
        }
    }

    // An unreadable index can fall back to an empty snapshot. No file may
    // be treated as disposable just because every key is absent.
    assert!(fdb::master_db().is_empty());
    assert_eq!(run("full")["issues"]["orphanShardFiles"]["count"], 5);
    for (path, contents) in saved {
        assert_eq!(fs::read(path).unwrap(), contents);
    }

    check_indexed_damage_and_blocked_migrations();
}

fn check_indexed_damage_and_blocked_migrations() {
    // Neither an invalid gzip nor a second member after {} proves emptiness.
    // The target of a migration may also be one of these files.
    let damaged = ["corrupt:corrupt", "trailing:trailing"];
    for key in damaged {
        fdb::set_shard(key, Utc::now());
    }
    let source = "misfiled:misfiled";
    let mut rows = fdb::ShardMap::new();
    for name in ["Unique", "Trailing"] {
        let url = format!("https://example.test/{name}");
        let mut row = TorrentDetails::new("other", &["movie"], &url, name);
        row.name = name.to_owned();
        rows.insert(url, row);
    }
    fdb::write_gz_json(&fdb::path_db(source), &rows);
    fdb::set_shard(source, Utc::now());
    let saved = ["unique:unique", damaged[0], damaged[1]].map(|key| {
        let path = fdb::path_db(key);
        let bytes = fs::read(&path).unwrap();
        (path, bytes)
    });

    for mode in ["report", "safe", "full"] {
        let report = run(mode);
        let issues = &report["issues"];
        assert_eq!(issues["bucketMismatch"]["count"], 2);
        assert_eq!(issues["unreadableShardFile"]["count"], 2);
        assert_eq!(issues["emptyShardListed"]["count"], 0);
        assert_eq!(report["fixed"]["migrated"], 0);
        assert!(!fdb::master_db().contains_key("unique:unique"));
        assert!(damaged
            .iter()
            .all(|key| fdb::master_db().contains_key(*key)));
        assert_eq!(fdb::read_shard(&fdb::path_db(source)).unwrap().len(), 2);
        for (path, contents) in &saved {
            assert_eq!(fs::read(path).unwrap(), *contents, "{mode}: {path}");
        }
    }
}
