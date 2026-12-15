// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use crab_ops::sync::keys::{self, Access, SyncKey, KEYS_PATH, KEY_HEADER};
use serde_json::Value;
use std::fs;
use tower::ServiceExt;

mod common;

async fn request(method: Method, action: &str, name: &str, expected: StatusCode) -> Value {
    let req = Request::builder()
        .method(method)
        .uri(format!("/cron/sync/keys/{action}?name={name}"))
        .body(Body::empty())
        .unwrap();
    let response = crab_ops::sync::router().oneshot(req).await.unwrap();
    assert_eq!(response.status(), expected);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    if expected == StatusCode::METHOD_NOT_ALLOWED {
        return Value::Null;
    }
    let value: Value = serde_json::from_slice(&body).unwrap();
    if expected.is_server_error() {
        assert_eq!(value["ok"], false);
        assert!(value["error"].is_string());
        assert!(value.get("key").is_none());
    }
    value
}

fn on_disk() -> Vec<SyncKey> {
    serde_json::from_slice(&fs::read(KEYS_PATH).unwrap()).unwrap()
}

// A file in place of the parent directory simulates a write failure even under root.
fn block_writes() {
    fs::rename("Data/temp", "Data/saved").unwrap();
    fs::write("Data/temp", "").unwrap();
}

fn restore_writes() {
    fs::remove_file("Data/temp").unwrap();
    fs::rename("Data/saved", "Data/temp").unwrap();
}

#[tokio::test]
async fn key_changes_survive_storage_failures() {
    common::enter_temp_cwd("sync-keys");
    let failed = StatusCode::SERVICE_UNAVAILABLE;
    let ok = StatusCode::OK;
    let name = "home-box";

    for action in ["create", "revoke", "enable", "delete"] {
        request(Method::GET, action, name, StatusCode::METHOD_NOT_ALLOWED).await;
    }

    fs::write(KEYS_PATH, "broken").unwrap();
    request(Method::POST, "create", name, failed).await;
    assert_eq!(fs::read_to_string(KEYS_PATH).unwrap(), "broken");
    let mut headers = HeaderMap::new();
    headers.insert(KEY_HEADER, HeaderValue::from_static("unknown"));
    assert_eq!(keys::check(&headers, None, "").await, Access::Unavailable);
    assert!(keys::list().await.is_err());
    fs::remove_file(KEYS_PATH).unwrap();

    let created = request(Method::POST, "create", name, ok).await;
    let key = created["key"].as_str().unwrap();
    assert_eq!(on_disk()[0].key, key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(KEYS_PATH).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let mut headers = HeaderMap::new();
    let ip = "192.0.2.1";
    assert_eq!(keys::check(&headers, None, ip).await, Access::Anonymous);
    let query = format!("time=1&synckey={key}");
    assert_eq!(
        keys::check(&headers, Some(&query), ip).await,
        Access::Named(name.into())
    );
    headers.insert(KEY_HEADER, HeaderValue::from_static("wrong"));
    assert_eq!(
        keys::check(&headers, Some(&query), ip).await,
        Access::Rejected
    );
    headers.insert(KEY_HEADER, HeaderValue::from_str(key).unwrap());
    let listed = keys::list().await.unwrap();
    assert_eq!(listed[0]["name"], name);
    assert_ne!(listed[0]["key"], key);
    assert_eq!(listed[0]["lastIp"], ip);

    block_writes();
    request(Method::POST, "revoke", name, failed).await;
    assert_eq!(keys::check(&headers, None, ip).await, Access::Rejected);
    request(Method::POST, "enable", name, failed).await;
    request(Method::POST, "create", "other", failed).await;
    assert_eq!(keys::check(&headers, None, ip).await, Access::Rejected);
    assert_eq!(keys::list().await.unwrap().len(), 1);
    assert!(keys::save_if_dirty().await.is_err());
    restore_writes();
    keys::save_if_dirty().await.unwrap();
    assert!(on_disk()[0].disabled);
    assert_eq!(on_disk()[0].lastIp, ip);

    assert_eq!(request(Method::POST, "enable", name, ok).await["ok"], true);
    assert_eq!(
        keys::check(&headers, None, ip).await,
        Access::Named(name.into())
    );
    assert!(!on_disk()[0].disabled);
    block_writes();
    request(Method::POST, "delete", name, failed).await;
    assert_eq!(keys::check(&headers, None, ip).await, Access::Rejected);
    restore_writes();
    keys::save_if_dirty().await.unwrap();
    assert!(on_disk().is_empty());
    assert_eq!(request(Method::POST, "delete", name, ok).await["ok"], false);

    // Both changes must survive a racing usage snapshot and each other.
    let (a, b) = tokio::join!(
        request(Method::POST, "create", "first", ok),
        request(Method::POST, "create", "second", ok),
    );
    assert_eq!(a["ok"], true);
    assert_eq!(b["ok"], true);
    let query = format!("synckey={}", a["key"].as_str().unwrap());
    assert_eq!(
        keys::check(&HeaderMap::new(), Some(&query), ip).await,
        Access::Named("first".into())
    );
    let (revoke, delete, flush) = tokio::join!(
        request(Method::POST, "revoke", "first", ok),
        request(Method::POST, "delete", "second", ok),
        keys::save_if_dirty(),
    );
    assert_eq!(revoke["ok"], true);
    assert_eq!(delete["ok"], true);
    flush.unwrap();
    let saved = on_disk();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].name, "first");
    assert!(saved[0].disabled);
    assert_eq!(saved[0].lastIp, ip);
}
