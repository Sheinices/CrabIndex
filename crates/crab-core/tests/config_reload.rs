// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! This test owns the process-wide configuration and working directory.

use crab_core::config::{self, CONFIG_FILE_JSON, CONFIG_FILE_YAML};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn write_yaml(text: &str, timestamp: u64) {
    fs::write(CONFIG_FILE_YAML, text).unwrap();
    let file = fs::OpenOptions::new()
        .write(true)
        .open(CONFIG_FILE_YAML)
        .unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(timestamp))
        .unwrap();
}

#[test]
fn rejected_snapshots_never_replace_a_working_configuration() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-reload-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    crab_core::ensure_data_dirs();

    fs::write(CONFIG_FILE_JSON, r#"{"listenport": 9321, "web": false}"#).unwrap();
    write_yaml("tracks: {enable: false}", 1_800_000_000);
    for _ in 0..2 {
        let error = config::try_conf().unwrap_err();
        assert!(error.contains("init.yaml") && error.contains("tracks"));
    }

    write_yaml("listenport: 9322\nweb: false", 1_800_000_000);
    let first = config::try_conf().unwrap();
    assert_eq!(first.listenport, 9322);
    let changes = Arc::new(AtomicUsize::new(0));
    let count = changes.clone();
    config::on_change(move |options| {
        assert_eq!(config::conf().listenport, options.listenport);
        count.fetch_add(1, Ordering::SeqCst);
    });

    write_yaml("listenport: test-private\nweb: true", 1_800_000_010);
    for _ in 0..2 {
        config::refresh_if_changed(None);
        assert!(Arc::ptr_eq(&config::conf(), &first));
        assert!(!config::conf().web);
    }
    assert_eq!(changes.load(Ordering::SeqCst), 0);
    let log = fs::read_to_string("Data/log/app.log").unwrap();
    assert_eq!(log.matches("init.yaml: listenport").count(), 1);
    assert_eq!(log.matches("applied (").count(), 1);
    assert!(!log.contains("test-private"));

    // A repaired file may retain the failed write's timestamp.
    write_yaml("listenport: 9323\nweb: true", 1_800_000_010);
    config::refresh_if_changed(None);
    config::refresh_if_changed(None);
    assert_eq!(config::conf().listenport, 9323);
    assert!(config::conf().web);
    assert_eq!(changes.load(Ordering::SeqCst), 1);

    fs::remove_file(CONFIG_FILE_YAML).unwrap();
    config::refresh_if_changed(None);
    assert_eq!(config::conf().listenport, 9321);
    assert_eq!(changes.load(Ordering::SeqCst), 2);
    fs::remove_file(CONFIG_FILE_JSON).unwrap();
    config::refresh_if_changed(None);
    assert_eq!(config::conf().listenport, 9321);
    assert_eq!(changes.load(Ordering::SeqCst), 2);

    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
