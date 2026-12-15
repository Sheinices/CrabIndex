// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Per-client keys for `/sync/*`. A key names a client in the peers list and can be revoked;
//! with `syncRequireKey: true` the host answers `/sync/*` only to requests that carry a valid
//! key (`X-CrabIndex-Key` header or `?synckey=`). Managed from the admin panel
//! (`/cron/sync/keys*`), stored in `Data/temp/sync_keys.json`.

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use rand::distributions::Alphanumeric;
use rand::rngs::OsRng;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io;
use tokio::sync::{Mutex, OnceCell};

pub const KEYS_PATH: &str = "Data/temp/sync_keys.json";
pub const KEY_HEADER: &str = "x-crabindex-key";
pub const KEY_QUERY: &str = "synckey";
const KEY_LEN: usize = 32;
const MAX_KEYS: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[allow(non_snake_case)]
pub struct SyncKey {
    /// Operator-chosen label, unique, shown in the peers list.
    pub name: String,
    pub key: String,
    pub createdAt: DateTime<Utc>,
    #[serde(default)]
    pub lastUsedAt: Option<DateTime<Utc>>,
    #[serde(default)]
    pub lastIp: String,
    #[serde(default)]
    pub disabled: bool,
}

struct KeyStore {
    entries: Vec<SyncKey>,
    dirty: bool,
}

static KEYS: OnceCell<Mutex<KeyStore>> = OnceCell::const_new();

async fn store() -> io::Result<&'static Mutex<KeyStore>> {
    KEYS.get_or_try_init(|| async {
        let entries = match tokio::fs::read_to_string(KEYS_PATH).await {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid sync key file"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Mutex::new(KeyStore {
            entries,
            dirty: false,
        }))
    })
    .await
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    Create,
    Revoke,
    Enable,
    Delete,
}

/// Outcome of looking at a request's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// Valid key: the client's name.
    Named(String),
    /// No key sent.
    Anonymous,
    /// A key was sent but it is unknown or disabled.
    Rejected,
    /// The key file could not be loaded.
    Unavailable,
}

fn valid_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.len() <= 40
        && n.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
}

fn mask(key: &str) -> String {
    if key.len() <= 8 || !key.is_ascii() {
        return "…".into();
    }
    format!("{}…{}", &key[..4], &key[key.len() - 4..])
}

/// Keys with the secret masked (`abcd…wxyz`), newest first.
pub async fn list() -> io::Result<Vec<Value>> {
    let g = store().await?.lock().await;
    let mut v: Vec<&SyncKey> = g.entries.iter().collect();
    v.sort_by(|a, b| b.createdAt.cmp(&a.createdAt));
    Ok(v.into_iter()
        .map(|k| {
            json!({
                "name": k.name,
                "key": mask(&k.key),
                "createdAt": k.createdAt,
                "lastUsedAt": k.lastUsedAt,
                "lastIp": k.lastIp,
                "disabled": k.disabled,
            })
        })
        .collect())
}

fn create(entries: &mut Vec<SyncKey>, name: &str) -> Result<Value, String> {
    if !valid_name(name) {
        return Err("name: 1-40 letters, digits, - _ . or space".into());
    }
    if entries.len() >= MAX_KEYS {
        return Err(format!("at most {MAX_KEYS} keys"));
    }
    if entries.iter().any(|k| k.name.eq_ignore_ascii_case(name)) {
        return Err("a key with this name exists".into());
    }
    let key: String = OsRng
        .sample_iter(&Alphanumeric)
        .take(KEY_LEN)
        .map(char::from)
        .collect();
    let k = SyncKey {
        name: name.to_string(),
        key: key.clone(),
        createdAt: Utc::now(),
        lastUsedAt: None,
        lastIp: String::new(),
        disabled: false,
    };
    entries.push(k);
    Ok(json!({ "ok": true, "name": name, "key": key }))
}

fn write_keys(entries: &[SyncKey]) -> io::Result<()> {
    let json = serde_json::to_string_pretty(entries).map_err(io::Error::other)?;
    crab_core::config::write_atomically_private(KEYS_PATH, &json)
}

/// Serialize admin changes with usage snapshots. Only publish grants after a successful
/// write. A failed revocation or deletion stays effective in memory until the next flush.
pub(super) async fn change(action: Change, name: &str) -> io::Result<Value> {
    let mut g = store().await?.lock().await;
    let name = name.trim();
    let mut next = g.entries.clone();
    let response = match action {
        Change::Create => match create(&mut next, name) {
            Ok(created) => created,
            Err(error) => return Ok(json!({ "ok": false, "error": error })),
        },
        Change::Revoke | Change::Enable | Change::Delete => {
            let Some(index) = next.iter().position(|k| k.name.eq_ignore_ascii_case(name)) else {
                return Ok(json!({ "ok": false, "error": "key not found" }));
            };
            if matches!(action, Change::Delete) {
                next.remove(index);
            } else {
                next[index].disabled = matches!(action, Change::Revoke);
            }
            json!({ "ok": true })
        }
    };
    // The blocking task owns the guard until the commit finishes, even if the
    // HTTP client disconnects. Other requests wait without blocking Tokio workers.
    tokio::task::spawn_blocking(move || {
        let result = write_keys(&next);
        if result.is_ok() || matches!(action, Change::Revoke | Change::Delete) {
            g.entries = next;
            g.dirty = result.is_err();
        }
        if g.dirty {
            super::KEY_RETRY.notify_one();
        }
        result.map(|()| response)
    })
    .await
    .map_err(io::Error::other)?
}

/// The raw key of a request: header first, then `?synckey=`.
pub fn key_from_request(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(v) = headers
        .get(KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(v.to_string());
    }
    let q = query?;
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == KEY_QUERY)
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.trim().is_empty())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Check a request's key and, when valid, note the use (time and ip).
pub async fn check(headers: &HeaderMap, query: Option<&str>, ip: &str) -> Access {
    let Some(raw) = key_from_request(headers, query) else {
        return Access::Anonymous;
    };
    let Ok(store) = store().await else {
        return Access::Unavailable;
    };
    let mut g = store.lock().await;
    let mut matched: Option<usize> = None;
    for (idx, k) in g.entries.iter().enumerate() {
        if ct_eq(k.key.as_bytes(), raw.as_bytes()) {
            matched = Some(idx);
        }
    }
    match matched.map(|i| &mut g.entries[i]) {
        Some(k) if !k.disabled => {
            k.lastUsedAt = Some(Utc::now());
            if !ip.is_empty() && k.lastIp != ip {
                k.lastIp = ip.to_string();
            }
            let name = k.name.clone();
            g.dirty = true;
            Access::Named(name)
        }
        _ => Access::Rejected,
    }
}

pub async fn load() -> io::Result<()> {
    store().await.map(|_| ())
}

pub async fn save_if_dirty() -> io::Result<()> {
    let Some(store) = KEYS.get() else {
        return Ok(());
    };
    let mut g = store.lock().await;
    if !g.dirty {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || {
        write_keys(&g.entries)?;
        g.dirty = false;
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_validates_names_and_masks_secrets() {
        let mut entries = Vec::new();
        assert!(create(&mut entries, "").is_err());
        assert!(create(&mut entries, "bad/name").is_err());
        let v = create(&mut entries, "home-box").expect("created");
        let key = v["key"].as_str().unwrap();
        assert_eq!(key.len(), KEY_LEN);
        assert!(
            create(&mut entries, "HOME-box").is_err(),
            "names are unique, case-insensitive"
        );
        assert_eq!(entries.len(), 1);
        assert_ne!(mask(key), key);
    }
}
