// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Sync clients seen by this host. Every `/sync/*` request is attributed to a client by its
//! trusted resolved IP (`crab_core::net::ResolvedClientIp`, else TCP peer); CrabIndex clients
//! also send `X-CrabIndex-Version`. The registry lives in memory (bounded to [`MAX_PEERS`]) and
//! is saved to `Data/temp/sync_peers.json` by the sync worker so it survives restarts.

use axum::extract::ConnectInfo;
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use crab_core::net::ResolvedClientIp;
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};

pub const PEERS_PATH: &str = "Data/temp/sync_peers.json";
/// Clients not seen for this long are dropped from the list.
const KEEP_DAYS: i64 = 30;
/// Upper bound on tracked peers (evicts oldest anonymous peers first).
pub const MAX_PEERS: usize = 2_000;
const EVICT_SLACK: usize = 100;
pub const VERSION_HEADER: &str = "x-crabindex-version";
/// Compact JSON the client sends with `/sync/conf`: `{buckets, issues, errors, check, idIndex}`.
pub const STATUS_HEADER: &str = "x-crabindex-status";
const STATUS_MAX_BYTES: usize = 2048;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[allow(non_snake_case)]
pub struct Peer {
    pub ip: String,
    /// `X-CrabIndex-Version`, empty for jacred-style clients.
    pub version: String,
    pub firstSeen: DateTime<Utc>,
    pub lastSeen: DateTime<Utc>,
    pub requests: u64,
    /// `time` cursor of the last `/sync/fdb/torrents` request (fileTime), 0 when unknown.
    pub lastCursor: i64,
    /// Last full pass of slim rows (`spidr=true`).
    pub lastSpidr: Option<DateTime<Utc>>,
    /// Last `/sync/fdb/digest` request (integrity check).
    pub lastCheck: Option<DateTime<Utc>>,
    /// Last `/sync/fdb?key=` request (bucket refetch).
    pub lastRefetch: Option<DateTime<Utc>>,
    /// Self-reported state (`X-CrabIndex-Status`), CrabIndex clients only.
    #[serde(default)]
    pub status: Option<serde_json::Value>,
    #[serde(default)]
    pub statusAt: Option<DateTime<Utc>>,
    /// Name of the sync key the client used (see `keys.rs`), empty for anonymous clients.
    #[serde(default)]
    pub name: String,
}

static PEERS: Lazy<RwLock<HashMap<String, Peer>>> = Lazy::new(|| RwLock::new(HashMap::new()));
static DIRTY: AtomicBool = AtomicBool::new(false);
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// What a `/sync/*` request was for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    Conf { status: Option<serde_json::Value> },
    Torrents { cursor: i64, spidr: bool },
    Bucket,
    Digest,
}

/// Trusted client IP resolved by the host pipeline, falling back to the TCP socket peer.
/// Never blindly trusts unauthenticated proxy headers from untrusted peers.
pub fn client_ip(
    resolved: Option<&ResolvedClientIp>,
    peer: Option<&ConnectInfo<SocketAddr>>,
) -> String {
    if let Some(ip) = resolved.and_then(|r| r.0) {
        return ip.to_string();
    }
    peer.map(|p| p.0.ip().to_string()).unwrap_or_default()
}

/// Parsed `X-CrabIndex-Status` with only the known fields kept (untrusted input).
pub fn client_status(headers: &HeaderMap) -> Option<serde_json::Value> {
    let raw = headers.get(STATUS_HEADER)?.to_str().ok()?;
    if raw.len() > STATUS_MAX_BYTES {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let mut out = serde_json::Map::new();
    for k in ["buckets", "issues", "errors", "idIndex"] {
        if let Some(x) = v.get(k) {
            if x.is_number() || x.is_boolean() {
                out.insert(k.into(), x.clone());
            }
        }
    }
    if let Some(chk) = v.get("check").filter(|c| c.is_object()) {
        let mut c = serde_json::Map::new();
        for k in ["at", "ok", "remaining", "missing", "mismatched", "extra"] {
            if let Some(x) = chk.get(k) {
                if x.is_number()
                    || x.is_boolean()
                    || (x.is_string() && x.as_str().map(|s| s.len() <= 40).unwrap_or(false))
                {
                    c.insert(k.into(), x.clone());
                }
            }
        }
        out.insert("check".into(), serde_json::Value::Object(c));
    }
    Some(serde_json::Value::Object(out))
}

pub fn client_version(headers: &HeaderMap) -> String {
    headers
        .get(VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().chars().take(40).collect())
        .unwrap_or_default()
}

/// Batch evictions on the request path, but apply the exact limit to disk snapshots.
fn evict_if_needed(g: &mut HashMap<String, Peer>, slack: usize) {
    if g.len() <= MAX_PEERS + slack {
        return;
    }
    let excess = g.len().saturating_sub(MAX_PEERS);
    // Evict oldest anonymous peers first; keep keyed/named clients whenever possible.
    let mut order: Vec<(bool, DateTime<Utc>, String)> = g
        .iter()
        .map(|(k, p)| (!p.name.is_empty(), p.lastSeen, k.clone()))
        .collect();
    order.select_nth_unstable(excess);
    for (_, _, k) in order.into_iter().take(excess) {
        g.remove(&k);
    }
}

pub fn record(ip: &str, version: &str, hit: Hit) {
    if ip.is_empty() {
        return;
    }
    let now = Utc::now();
    let mut g = PEERS.write();
    let p = g.entry(ip.to_string()).or_insert_with(|| Peer {
        ip: ip.to_string(),
        version: String::new(),
        firstSeen: now,
        lastSeen: now,
        requests: 0,
        lastCursor: 0,
        lastSpidr: None,
        lastCheck: None,
        lastRefetch: None,
        status: None,
        statusAt: None,
        name: String::new(),
    });
    p.lastSeen = now;
    p.requests += 1;
    if !version.is_empty() {
        p.version = version.to_string();
    }
    match hit {
        Hit::Conf { status } => {
            if let Some(st) = status {
                p.status = Some(st);
                p.statusAt = Some(now);
            }
        }
        Hit::Torrents { cursor, spidr } => {
            if spidr {
                p.lastSpidr = Some(now);
            } else if cursor > 0 {
                p.lastCursor = cursor;
            }
        }
        Hit::Bucket => p.lastRefetch = Some(now),
        Hit::Digest => p.lastCheck = Some(now),
    }
    evict_if_needed(&mut g, EVICT_SLACK);
    DIRTY.store(true, Ordering::Relaxed);
}

/// Attach the key name to the client (called by the sync gate before the handler records the hit).
pub fn note_name(ip: &str, name: &str) {
    if ip.is_empty() || name.is_empty() {
        return;
    }
    let mut g = PEERS.write();
    if let Some(p) = g.get_mut(ip) {
        if p.name != name {
            p.name = name.to_string();
            DIRTY.store(true, Ordering::SeqCst);
        }
    } else {
        let now = Utc::now();
        g.insert(
            ip.to_string(),
            Peer {
                ip: ip.to_string(),
                version: String::new(),
                firstSeen: now,
                lastSeen: now,
                requests: 0,
                lastCursor: 0,
                lastSpidr: None,
                lastCheck: None,
                lastRefetch: None,
                status: None,
                statusAt: None,
                name: name.to_string(),
            },
        );
        evict_if_needed(&mut g, EVICT_SLACK);
        DIRTY.store(true, Ordering::SeqCst);
    }
}

/// Clients by last activity, newest first.
pub fn list() -> Vec<Peer> {
    let mut v: Vec<Peer> = PEERS.read().values().cloned().collect();
    v.sort_by(|a, b| b.lastSeen.cmp(&a.lastSeen));
    v
}

pub fn load() {
    let Ok(s) = std::fs::read_to_string(PEERS_PATH) else {
        return;
    };
    let Ok(list) = serde_json::from_str::<Vec<Peer>>(&s) else {
        return;
    };
    let cutoff = Utc::now() - chrono::Duration::days(KEEP_DAYS);
    let count = list.len();
    let mut g = PEERS.write();
    for p in list.into_iter().filter(|p| p.lastSeen >= cutoff) {
        g.insert(p.ip.clone(), p);
    }
    evict_if_needed(&mut g, 0);
    if g.len() < count {
        g.shrink_to_fit();
        DIRTY.store(true, Ordering::Release);
    }
}

/// Save when something changed; drops clients idle for more than [`KEEP_DAYS`].
pub fn save_if_dirty() {
    let _guard = SAVE_LOCK.lock();
    if !DIRTY.swap(false, Ordering::AcqRel) {
        return;
    }
    let cutoff = Utc::now() - chrono::Duration::days(KEEP_DAYS);
    let mut list: Vec<Peer> = {
        let mut g = PEERS.write();
        g.retain(|_, p| p.lastSeen >= cutoff);
        evict_if_needed(&mut g, 0);
        g.values().cloned().collect()
    };
    list.sort_by(|a, b| b.lastSeen.cmp(&a.lastSeen));
    let result = serde_json::to_string_pretty(&list)
        .map_err(std::io::Error::other)
        .and_then(|json| crab_core::config::write_atomically_private(PEERS_PATH, &json));
    if let Err(e) = result {
        DIRTY.store(true, Ordering::Release);
        crab_core::log::error(crab_core::log::cat::SYNC, format!("{PEERS_PATH}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn ip_uses_resolved_extension_then_socket() {
        let peer = ConnectInfo("10.0.0.5:4444".parse::<SocketAddr>().unwrap());
        assert_eq!(client_ip(None, Some(&peer)), "10.0.0.5");
        let resolved = ResolvedClientIp(Some("198.51.100.2".parse().unwrap()));
        assert_eq!(client_ip(Some(&resolved), Some(&peer)), "198.51.100.2");
        assert_eq!(client_ip(None, None), "");
    }

    #[test]
    fn record_tracks_cursor_spidr_and_version() {
        record("198.51.100.7", "", Hit::Conf { status: None });
        record(
            "198.51.100.7",
            "1.2.3",
            Hit::Torrents {
                cursor: 42,
                spidr: false,
            },
        );
        record(
            "198.51.100.7",
            "",
            Hit::Torrents {
                cursor: 0,
                spidr: true,
            },
        );
        record("198.51.100.7", "", Hit::Digest);
        let p = list()
            .into_iter()
            .find(|p| p.ip == "198.51.100.7")
            .expect("peer");
        assert_eq!(
            (p.requests, p.version.as_str(), p.lastCursor),
            (4, "1.2.3", 42)
        );
        assert!(p.lastSpidr.is_some() && p.lastCheck.is_some() && p.lastRefetch.is_none());
        record("", "x", Hit::Conf { status: None });
        assert!(list().iter().all(|p| !p.ip.is_empty()));
    }

    #[test]
    fn status_header_keeps_known_fields_only() {
        let mut h = HeaderMap::new();
        h.insert(STATUS_HEADER, HeaderValue::from_static(r#"{"buckets":5,"issues":2,"errors":1,"idIndex":true,"check":{"at":"2026-09-29T20:40:31Z","remaining":0,"ok":true,"junk":"x"},"evil":"<script>"}"#));
        let st = client_status(&h).expect("status");
        assert_eq!(st["buckets"], 5);
        assert_eq!(st["check"]["remaining"], 0);
        assert!(st.get("evil").is_none() && st["check"].get("junk").is_none());
        h.insert(STATUS_HEADER, HeaderValue::from_static("not json"));
        assert!(client_status(&h).is_none());
        record(
            "198.51.100.9",
            "1.2.3",
            Hit::Conf {
                status: Some(st.clone()),
            },
        );
        let p = list()
            .into_iter()
            .find(|p| p.ip == "198.51.100.9")
            .expect("peer");
        assert_eq!(
            p.status.as_ref().map(|s| s["issues"].as_i64()),
            Some(Some(2))
        );
        assert!(p.statusAt.is_some());
    }
}
