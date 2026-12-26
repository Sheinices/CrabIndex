// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Exercise startup before any listener or maintenance job may run.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

struct Installation(PathBuf);

impl Installation {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("crab-startup-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    async fn run_maintenance(&self, mode: &str) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crabindex"));
        command
            .arg("maintain")
            .arg(format!("--mode={mode}"))
            .current_dir(&self.0)
            .kill_on_drop(true);
        timeout(Duration::from_secs(10), command.output())
            .await
            .expect("maintenance timed out")
            .unwrap()
    }

    async fn maintain(&self, mode: &str) -> serde_json::Value {
        let result = self.run_maintenance(mode).await;
        assert!(result.status.success(), "{result:?}");
        let report = fs::read(self.0.join("Data/temp/maintenance-last.json")).unwrap();
        serde_json::from_slice(&report).unwrap()
    }

    async fn assert_rejected(&self, args: &[&str], file: &str, reason: &str) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crabindex"));
        command.args(args).current_dir(&self.0).kill_on_drop(true);
        let result = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("CrabIndex kept running with an invalid configuration")
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(file), "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        let stdout = String::from_utf8_lossy(&result.stdout);
        let log = fs::read_to_string(self.0.join("Data/log/app.log")).unwrap_or_default();
        for output in [stdout.as_ref(), stderr.as_ref(), &log] {
            assert!(!output.contains("test-private"));
            assert!(!output.contains("applied ("));
            assert!(!output.contains("generated admin credentials"));
            assert!(!output.contains("listening on"));
        }
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn offline_checks_leave_unavailable_indexes_and_sync_checkpoints_intact() {
    let dir = Installation::new();
    fs::write(dir.0.join("init.yaml"), "fdbPathLevels: 2\n").unwrap();
    fs::create_dir_all(dir.0.join("Data/temp")).unwrap();
    fs::create_dir_all(dir.0.join("Data/fdb/aa")).unwrap();
    let master = dir.0.join("Data/masterDb.bz");
    let sync = dir.0.join("Data/temp/lastsync.txt");
    let shard = dir.0.join("Data/fdb/aa").join("b".repeat(30));
    fs::write(&sync, "checkpoint").unwrap();
    fs::write(&shard, b"preserve").unwrap();

    for contents in [None, Some(b"broken index".to_vec())] {
        if let Some(data) = &contents {
            fs::write(&master, data).unwrap();
        }
        for mode in ["report", "safe", "full"] {
            let report = dir.maintain(mode).await;
            assert_eq!(report["totals"]["fdbKeys"], 0);
            assert!(report["warning"].as_str().unwrap().contains("masterDb"));
            assert_eq!(fs::read(&master).ok(), contents);
            assert_eq!(fs::read(&sync).unwrap(), b"checkpoint");
            assert_eq!(fs::read(&shard).unwrap(), b"preserve");
        }
    }

    // A report may read the former date-only format without converting it.
    let legacy = serde_json::json!({"old:old": "2026-07-14T08:18:00Z"});
    crab_core::fdb::write_gz_json(master.to_str().unwrap(), &legacy);
    let before = fs::read(&master).unwrap();
    assert_eq!(dir.maintain("report").await["totals"]["fdbKeys"], 1);
    assert_eq!(fs::read(&master).unwrap(), before);
}

#[tokio::test]
async fn maintenance_reports_failed_index_and_report_writes() {
    let dir = Installation::new();
    fs::write(dir.0.join("init.yaml"), "fdbPathLevels: 2\n").unwrap();
    let master = dir.0.join("Data/masterDb.bz");
    let snapshot = serde_json::json!({
        "missing:missing": {"fileTime": 1, "updateTime": "2026-07-14T08:18:00Z"}
    });
    crab_core::fdb::write_gz_json(master.to_str().unwrap(), &snapshot);
    let before = fs::read(&master).unwrap();
    let blocked = dir.0.join("Data/masterDb.bz.tmp");
    fs::create_dir(&blocked).unwrap();
    let failure = dir.run_maintenance("full").await;
    assert_eq!(failure.status.code(), Some(1));
    assert_eq!(fs::read(&master).unwrap(), before);
    let path = dir.0.join("Data/temp/maintenance-last.json");
    let report: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(report["ok"], false);
    assert!(report["error"].as_str().unwrap().contains("masterDb"));
    fs::remove_dir(blocked).unwrap();
    assert_eq!(dir.maintain("full").await["ok"], true);
    let saved: serde_json::Value = crab_core::fdb::read_gz_json(master.to_str().unwrap()).unwrap();
    assert_eq!(saved, serde_json::json!({}));

    fs::remove_file(&path).unwrap();
    fs::create_dir(path).unwrap();
    let failure = dir.run_maintenance("report").await;
    assert_eq!(failure.status.code(), Some(1));
    let output = String::from_utf8_lossy(&failure.stdout);
    assert!(output.contains("failed to write Data/temp/maintenance-last.json"));
    assert!(!output.contains("report written"));
}

#[tokio::test]
async fn full_maintenance_keeps_keys_from_the_other_supported_layout() {
    for (configured, existing) in [(1, 2), (2, 1)] {
        let dir = Installation::new();
        fs::write(
            dir.0.join("init.yaml"),
            format!("fdbPathLevels: {configured}\n"),
        )
        .unwrap();
        let master = dir.0.join("Data/masterDb.bz");
        let key = "test:test";
        let shard = dir.0.join(crab_core::fdb::shard_path(key, existing));
        let snapshot = serde_json::json!({
            key: {"fileTime": 1, "updateTime": "2026-07-14T08:18:00Z"}
        });
        crab_core::fdb::write_gz_json(master.to_str().unwrap(), &snapshot);
        crab_core::fdb::write_gz_json(shard.to_str().unwrap(), &serde_json::json!({"u": null}));
        let before = fs::read(&master).unwrap();
        let contents = fs::read(&shard).unwrap();
        let report = dir.maintain("full").await;
        assert_eq!(report["issues"]["shardLayoutMismatch"]["count"], 1);
        assert_eq!(report["issues"]["orphanShardFiles"]["count"], 0);
        assert_eq!(report["fixed"]["missingShardKeysRemoved"], 0);
        assert_eq!(fs::read(master).unwrap(), before);
        assert_eq!(fs::read(shard).unwrap(), contents);
    }
}

#[tokio::test]
async fn invalid_yaml_is_never_rewritten_or_bypassed_by_json() {
    let dir = Installation::new();
    let yaml = dir.0.join("init.yaml");
    let json = dir.0.join("init.conf");
    let alternate = r#"{"listenip":"127.0.0.1","listenport":9123}"#;
    fs::write(&json, alternate).unwrap();

    for (input, reason) in [
        ("apikey: test-private\ntracks: {enable: false}", "tracks"),
        ("admin: [test-private]", "admin"),
        ("listenport: test-private", "listenport"),
        ("listenport: .nan", "listenport"),
        ("listenport: 9200\nlistenport: 9117", "YAML"),
        ("listenport: 0", "listenport"),
        ("listenip: test-private", "listenip"),
        ("devkey: test-private\nweb: [", "line"),
        ("# truncated", "root"),
        ("", "root"),
    ] {
        fs::write(&yaml, input).unwrap();
        dir.assert_rejected(&[], "init.yaml", reason).await;
        assert_eq!(fs::read_to_string(&yaml).unwrap(), input);
        assert_eq!(fs::read_to_string(&json).unwrap(), alternate);
    }
}

#[tokio::test]
async fn invalid_json_stops_server_admin_and_offline_maintenance() {
    let dir = Installation::new();
    let path = dir.0.join("init.conf");
    let input = r#"{"devkey":"test-private","admin":{"token":"existing-token"},"tracks":{}}"#;
    fs::write(&path, input).unwrap();
    for args in [&[][..], &["admin"], &["maintain", "--mode=safe"]] {
        dir.assert_rejected(args, "init.conf", "tracks").await;
    }
    assert!(!dir.0.join("Data/temp/maintenance-last.json").exists());
    assert!(!dir.0.join("init.yaml").exists());
    assert_eq!(fs::read_to_string(path).unwrap(), input);
}

#[cfg(unix)]
#[tokio::test]
async fn credential_write_error_is_visible_even_with_logging_disabled() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Installation::new();
    let path = dir.0.join("init.yaml");
    let input = "listenip: 127.0.0.1\nlogging:\n  defaultLevel: None\n";
    fs::write(&path, input).unwrap();
    let permissions = fs::metadata(&dir.0).unwrap().permissions();
    fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o500)).unwrap();
    // A privileged test process may still write to a read-only directory.
    if fs::File::create(dir.0.join("probe")).is_err() {
        dir.assert_rejected(&[], "init.yaml", "cannot prepare admin credentials")
            .await;
    }
    fs::set_permissions(&dir.0, permissions).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), input);
}

#[cfg(unix)]
#[tokio::test]
async fn dangling_config_link_does_not_trigger_first_run() {
    let dir = Installation::new();
    let link = dir.0.join("init.yaml");
    std::os::unix::fs::symlink("missing-volume.yaml", &link).unwrap();
    fs::write(dir.0.join("init.conf"), "{}").unwrap();
    dir.assert_rejected(&[], "init.yaml", "[fatal]").await;
    assert!(link.is_symlink());
    assert!(!link.exists());
}
