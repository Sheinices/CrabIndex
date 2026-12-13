// SPDX-License-Identifier: AGPL-3.0-or-later

use crab_core::config::{set_current, AppOptions};
use crab_core::models::TorrentDetails;
use crab_core::{fdb, time};
use crab_tracks::{stats, tracks::stats_cache};
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn topic(id: i32, name: &str) -> TorrentDetails {
    let url = format!("https://rutracker.org/forum/viewtopic.php?t={id}");
    let mut row = TorrentDetails::new("rutracker", &["sport"], url, name);
    row.name = name.into();
    row.magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into();
    row
}

async fn wait_for_count(expected: i32) {
    tokio::time::timeout(Duration::from_secs(360), async {
        loop {
            let rows: Vec<Value> = serde_json::from_str(&stats::read_all_json()).unwrap();
            if rows.len() == 1
                && rows[0]["alltorrents"] == expected
                && stats_cache::stats_cache_updated_at().is_some()
                && stats::history_json(1)["trackers"]["rutracker"]["new"][0] == expected
            {
                assert_eq!(rows[0]["newtor"], expected);
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("tracker counters did not refresh within six minutes");
}

#[tokio::test(start_paused = true)]
async fn dirty_shards_refresh_between_full_passes_and_replays_do_not_inflate_counts() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-stats-refresh-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let mut config = AppOptions::default();
    config.timeStatsUpdate = 90;
    config.scanReadsPerSecond = 0;
    set_current(config);
    fdb::add_or_update(&[topic(1, "First")]);
    let shutdown = CancellationToken::new();
    let worker = tokio::spawn(stats::run_cron(shutdown.clone()));
    wait_for_count(1).await;
    let full = stats_cache::stats_cache_updated_at().unwrap();

    fdb::add_or_update(&[topic(1, "First"), topic(2, "Second"), topic(3, "Second")]);
    wait_for_count(3).await;
    assert_eq!(stats_cache::stats_cache_updated_at(), Some(full));
    assert_eq!(stats::history_json(1)["trackers"]["rutracker"]["new"][0], 3);

    fdb::remove_by_id(&fdb::key_db("First", ""), "rutracker", 1);
    fdb::remove_by_id(&fdb::key_db("Second", ""), "rutracker", 2);
    wait_for_count(1).await;
    let today = time::now()
        .date_naive()
        .and_time(chrono::NaiveTime::MIN)
        .and_utc();
    let scan = stats::scan_fdb(today);
    let published: Value = serde_json::from_str(&stats::read_all_json()).unwrap();
    assert_eq!(published, stats::tracker_stats_json(&scan.trackers));
    assert_eq!(stats_cache::stats_cache_updated_at(), Some(full));
    shutdown.cancel();
    worker.await.unwrap();
    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
