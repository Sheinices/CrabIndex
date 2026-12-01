use crab_core::config::{self, AppOptions};
use crab_core::fdb;
use crab_core::models::TorrentDetails;

#[test]
fn failed_writes_retry_and_clean_shards_are_not_rewritten() {
    let original_dir = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-persistence-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let mut options = AppOptions::default();
    options.evercache.enable = true;
    options.evercache.validHour = 0;
    options.logFdb = false;
    config::set_current(options);

    let key = fdb::key_for_torrent("Persistence Test", "Persistence Test");
    let torrent = TorrentDetails::new(
        "rutor",
        &["movie"],
        "https://example.test/persistence",
        "Persistence Test",
    );
    let guard = fdb::open_write(&key).unwrap();
    guard.modify(|rows| {
        rows.insert(torrent.url.clone(), torrent);
        true
    });
    fdb::set_shard(&key, crab_core::time::now());
    let path = fdb::path_for_key(&key);
    std::fs::create_dir(&path).unwrap();
    guard.save_changes_if_needed();
    std::fs::remove_dir(&path).unwrap();
    guard.save_changes_if_needed();
    assert_eq!(fdb::read_shard(&path).unwrap().len(), 1);

    std::fs::remove_file(&path).unwrap();
    guard.save_changes_if_needed();
    assert!(
        !std::path::Path::new(&path).exists(),
        "a clean shard must not be rewritten"
    );
    guard.save_now();
    assert_eq!(fdb::read_shard(&path).unwrap().len(), 1);

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    guard.save_now();
    std::fs::remove_dir(&path).unwrap();
    guard.save_changes_if_needed();
    assert_eq!(
        fdb::read_shard(&path).unwrap().len(),
        1,
        "failed forced writes must remain dirty"
    );
    drop(guard);

    std::fs::create_dir("Data/masterDb.bz").unwrap();
    assert!(!fdb::save_changes_if_dirty());
    assert!(fdb::is_master_db_dirty());
    std::fs::remove_dir("Data/masterDb.bz").unwrap();
    assert!(fdb::save_changes_if_dirty());
    assert!(!fdb::is_master_db_dirty());
    let saved: std::collections::HashMap<String, crab_core::models::MasterDbShard> =
        fdb::read_gz_json("Data/masterDb.bz").unwrap();
    assert!(saved.contains_key(&key));
    assert!(!fdb::save_changes_if_dirty());

    // A damaged shard must never become an empty writable cache entry.
    let bad_key = fdb::key_for_torrent("Unreadable", "Unreadable");
    let bad_path = fdb::path_for_key(&bad_key);
    let damaged = b"incomplete gzip";
    std::fs::write(&bad_path, damaged).unwrap();
    assert!(fdb::open_read(&bad_key, true, true).is_empty());
    assert!(fdb::open_write(&bad_key).is_none());
    let mut replacement =
        TorrentDetails::new("rutor", &["movie"], "http://example.test/2", "Unreadable");
    replacement.name = "Unreadable".into();
    replacement.originalname = replacement.name.clone();
    fdb::add_or_update(std::slice::from_ref(&replacement));
    assert_eq!(std::fs::read(&bad_path).unwrap(), damaged);

    let source = fdb::open_write(&key).unwrap();
    assert!(!source.migrate_or_restore(replacement.clone(), &bad_key));
    assert!(source.snapshot().contains_key(&replacement.url));
    drop(source);

    let malformed = serde_json::json!({"invalid": 7, "valid": replacement});
    fdb::write_gz_json(&bad_path, &malformed);
    assert_eq!(fdb::open_read(&bad_key, true, true).len(), 1);
    assert!(fdb::open_write(&bad_key).is_none());
    assert_eq!(
        fdb::read_gz_json::<serde_json::Value>(&bad_path).unwrap(),
        malformed
    );

    fdb::write_gz_json(&bad_path, &fdb::ShardMap::new());
    assert!(fdb::open_write(&bad_key).is_some());

    std::env::set_current_dir(original_dir).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
