// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

use chrono::{Duration, Utc};
use crab_ops::sync::peers::{self, Peer, MAX_PEERS, PEERS_PATH};
use std::fs;

mod common;

#[test]
fn old_peer_files_are_trimmed_and_rewritten_after_a_failed_save() {
    common::enter_temp_cwd("sync-peers");
    let now = Utc::now();
    let peers: Vec<_> = (0..MAX_PEERS + 3)
        .map(|index| {
            let last_seen = match index {
                0 => now - Duration::days(31),
                _ => now - Duration::seconds(index as i64),
            };
            serde_json::json!({
                "ip": format!("2001:db8::{index:x}"),
                "firstSeen": last_seen,
                "lastSeen": last_seen,
                "version": "",
                "lastCursor": 0,
                "requests": 1,
                "name": if index == MAX_PEERS + 2 { "named" } else { "" },
            })
        })
        .collect();
    fs::write(PEERS_PATH, serde_json::to_vec(&peers).unwrap()).unwrap();

    peers::load();
    let loaded = peers::list();
    assert_eq!(loaded.len(), MAX_PEERS);
    assert_eq!(loaded.first().unwrap().ip, "2001:db8::1");
    assert_eq!(loaded.last().unwrap().name, "named");
    assert!(!loaded.iter().any(|peer| peer.ip == "2001:db8::0"));

    fs::remove_file(PEERS_PATH).unwrap();
    fs::create_dir(PEERS_PATH).unwrap();
    peers::save_if_dirty();
    fs::remove_dir(PEERS_PATH).unwrap();
    peers::save_if_dirty();
    let saved: Vec<Peer> = serde_json::from_slice(&fs::read(PEERS_PATH).unwrap()).unwrap();
    assert_eq!(saved, loaded);
}
