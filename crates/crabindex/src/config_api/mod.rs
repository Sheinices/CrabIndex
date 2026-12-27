// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Configuration management API. The handlers are mounted at `/api/v1.0/config/*` but that
//! prefix is reachable only through the admin panel (`{admin.path}/api/config/*`, see
//! `crate::admin`); a direct request gets 404.
//!
//! Responses keep `null` members (the settings UI relies on them).

pub mod diff;
pub mod schema;
pub mod validator;

use axum::body::Bytes;
use axum::extract::RawQuery;
use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use crab_core::config;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use validator::{
    options_to_value, parse_content_to_value, parse_options, validate_config_model,
    validate_config_object,
};

pub fn router() -> Router {
    Router::new()
        .route("/api/v1.0/config", get(get_config).post(save))
        .route("/api/v1.0/config/schema", get(schema_handler))
        .route("/api/v1.0/config/validate", post(validate))
        .route("/api/v1.0/config/diff", post(diff_handler))
        .route("/api/v1.0/config/render", post(render))
        .route("/api/v1.0/config/parse", post(parse))
        .route("/api/v1.0/config/format", post(format_handler))
}

fn config_json(payload: Value) -> Response {
    let mut r = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{}".into())
        .into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    r
}

fn fail(msg: &str) -> Response {
    config_json(json!({ "ok": false, "error": msg }))
}

/// A full document, or a partial update when `merge` is set.
#[derive(Debug, Default)]
pub struct ConfigSaveRequest {
    pub content: Option<String>,
    pub format: Option<String>,
    pub data: Option<Value>,
    /// `data` holds only the keys to change: they are merged into the current config. Without
    /// it `data` (or `content`) is the whole document and every key left out returns to its
    /// default - the admin panel sends full documents, scripts should send `merge: true`.
    pub merge: bool,
    /// Optional revision from GET config. Older clients may omit it.
    pub expected_revision: Option<String>,
}

/// `Ok(None)` for an empty body or a non-object root; `Err` for malformed JSON.
pub fn parse_request_body(text: &str) -> Result<Option<ConfigSaveRequest>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let Value::Object(obj) = root else {
        return Ok(None);
    };
    let content = match obj.get("content") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let format = match obj.get("format") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    };
    let data = match obj.get("data") {
        Some(v @ Value::Object(_)) => Some(v.clone()),
        _ => None,
    };
    let merge = matches!(obj.get("merge"), Some(Value::Bool(true)));
    let expected_revision = obj
        .get("expectedRevision")
        .filter(|value| !value.is_null())
        .map(|value| value.as_str().unwrap_or_default().to_owned());
    Ok(Some(ConfigSaveRequest {
        content,
        format,
        data,
        merge,
        expected_revision,
    }))
}

/// Objects merge key by key, everything else (scalars, arrays) is replaced by `patch`.
pub fn deep_merge(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                match b.get_mut(k) {
                    Some(slot) if slot.is_object() && v.is_object() => deep_merge(slot, v),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, p) => *b = p.clone(),
    }
}

fn read_body(bytes: &Bytes) -> Result<Option<ConfigSaveRequest>, Response> {
    let text = String::from_utf8_lossy(bytes);
    parse_request_body(&text).map_err(|e| {
        crab_core::log::error(
            crab_core::log::cat::CONFIG,
            format!("config api: invalid request body: {e}"),
        );
        crate::app::internal_error_response()
    })
}

fn resolve_payload(body: &ConfigSaveRequest) -> Result<Value, String> {
    if let Some(d) = &body.data {
        if body.merge {
            // patch over the running config, so a two-key request keeps everything else
            let mut current = validator::options_to_value(&crab_core::conf());
            deep_merge(&mut current, d);
            return Ok(current);
        }
        return Ok(d.clone());
    }
    match body.content.as_deref().filter(|c| !c.trim().is_empty()) {
        Some(c) => parse_content_to_value(c, body.format.as_deref()),
        None => Err("Укажите data или content".into()),
    }
}

fn example_path() -> &'static str {
    if std::path::Path::new("Data/example.yaml").exists() {
        "Data/example.yaml"
    } else {
        "Data/example.conf"
    }
}

fn source_info_value() -> Value {
    serde_json::to_value(config::get_config_source_info()).unwrap_or(Value::Null)
}

// Include both the running values and the file metadata. This detects a manual
// edit before hot reload, and consecutive saves on filesystems with coarse timestamps.
fn revision(info: &Value, data: &Value) -> String {
    let mut digest = Sha256::new();
    digest.update(info.to_string());
    digest.update(data.to_string());
    hex::encode(digest.finalize())
}

fn check_revision(expected: &str, current: &Value) -> Result<(), String> {
    if expected != revision(&source_info_value(), current) {
        return Err(
            "Конфигурация изменилась на сервере. Скопируйте нужные правки из редактора и нажмите «Перезагрузить»."
                .into(),
        );
    }
    Ok(())
}

async fn schema_handler() -> Response {
    config_json(json!({ "ok": true, "schema": schema::get() }))
}

fn query_param(raw: Option<&str>, name: &str) -> Option<String> {
    url::form_urlencoded::parse(raw?.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

async fn get_config(RawQuery(q): RawQuery) -> Response {
    let info = source_info_value();
    let fmt = query_param(q.as_deref(), "format")
        .or_else(|| info["format"].as_str().map(str::to_string))
        .unwrap_or_else(|| "yaml".into());
    let data = config::config_value(false);
    let content = config::render_config_value(&data, &fmt);
    let revision = revision(&info, &data);
    config_json(json!({
        "ok": true,
        "path": info["path"],
        "format": info["format"],
        "displayFormat": fmt,
        "exists": info["exists"],
        "lastModifiedUtc": info["lastModifiedUtc"],
        "revision": revision,
        "data": data,
        "content": content,
        "schema": schema::get(),
        "examplePath": example_path(),
        "sensitiveFields": schema::SENSITIVE_FIELD_NAMES,
        "note": "Полный конфиг. API доступен только из админ-панели.",
    }))
}

async fn validate(body: Bytes) -> Response {
    let body = match read_body(&body) {
        Ok(Some(b)) => b,
        Ok(None) => return fail("Тело запроса пусто"),
        Err(r) => return r,
    };
    let jo = match resolve_payload(&body) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let r = validate_config_object(&jo);
    config_json(json!({ "ok": r.ok, "error": r.error, "errors": r.errors, "warnings": r.warnings }))
}

async fn diff_handler(body: Bytes) -> Response {
    let body = match read_body(&body) {
        Ok(Some(b)) => b,
        Ok(None) => return fail("Тело запроса пусто"),
        Err(r) => return r,
    };
    let proposed = match resolve_payload(&body) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let current = config::config_value(false);
    if let Some(expected) = &body.expected_revision {
        if let Err(e) = check_revision(expected, &current) {
            return fail(&e);
        }
    }
    let validation = validate_config_object(&proposed);
    let diffs = diff::compute_config_diff(&current, &proposed, false);
    config_json(json!({
        "ok": true,
        "diffs": diffs,
        "changeCount": diffs.len(),
        "validation": {
            "ok": validation.ok,
            "error": validation.error,
            "errors": validation.errors,
            "warnings": validation.warnings,
        }
    }))
}

async fn render(body: Bytes) -> Response {
    let body = match read_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(data) = body.as_ref().and_then(|b| b.data.clone()) else {
        return fail("Укажите data");
    };
    let fmt = body.and_then(|b| b.format).unwrap_or_else(|| "yaml".into());
    config_json(
        json!({ "ok": true, "content": config::render_config_value(&data, &fmt), "format": fmt }),
    )
}

async fn parse(body: Bytes) -> Response {
    let body = match read_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(body) = body.filter(|b| {
        b.content
            .as_deref()
            .map(|c| !c.trim().is_empty())
            .unwrap_or(false)
    }) else {
        return fail("Укажите content");
    };
    match parse_content_to_value(
        body.content.as_deref().unwrap_or(""),
        body.format.as_deref(),
    ) {
        Ok(v) => config_json(json!({ "ok": true, "data": v })),
        Err(e) => fail(&e),
    }
}

/// Parse + validate + normalise; returns the normalised document.
fn prepare(jo: &Value) -> Result<Value, String> {
    let parsed = parse_options(jo)?;
    let v = validate_config_model(&parsed);
    if !v.ok {
        return Err(v.error.unwrap_or_else(|| "Ошибка валидации".into()));
    }
    Ok(options_to_value(&parsed))
}

async fn format_handler(body: Bytes) -> Response {
    let body = match read_body(&body) {
        Ok(Some(b)) => b,
        Ok(None) => return fail("Тело запроса пусто"),
        Err(r) => return r,
    };
    let jo = match resolve_payload(&body) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let fmt = body.format.clone().unwrap_or_else(|| "yaml".into());
    match prepare(&jo) {
        Ok(data) => {
            let content = config::render_config_value(&data, &fmt);
            config_json(json!({ "ok": true, "data": data, "content": content, "format": fmt }))
        }
        Err(e) => fail(&e),
    }
}

/// Serialise the read/modify/write cycle for both the editor and the FileDB
/// journal. Check the revision again here, even after a successful preview.
pub fn save_config_request(body: ConfigSaveRequest) -> Result<config::ConfigSourceInfo, String> {
    static SAVE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = SAVE_LOCK.lock();
    if let Some(expected) = &body.expected_revision {
        check_revision(expected, &config::config_value(false))?;
    }
    let jo = prepare(&resolve_payload(&body)?)?;
    let info = config::get_config_source_info();
    // The parser is chosen by path on reload. A YAML editor must never write YAML
    // into an existing init.conf, which is read exclusively as JSON.
    let output_format = info
        .format
        .as_deref()
        .or(body.format.as_deref())
        .unwrap_or("yaml");
    let target = info.path.clone().unwrap_or_else(|| {
        if output_format == "json" {
            config::CONFIG_FILE_JSON
        } else {
            config::CONFIG_FILE_YAML
        }
        .to_string()
    });
    let serialized = config::render_config_value(&jo, output_format);
    // the previous document survives one save as `{path}.bak`: a wrong full-document write
    // (a script that meant to change one key) is undone by copying it back
    if let Ok(prev) = std::fs::read_to_string(&target) {
        if prev != serialized {
            let _ = config::write_atomically_private(&format!("{target}.bak"), &prev);
        }
    }
    config::write_atomically_private(&target, &serialized).map_err(|e| e.to_string())?;
    config::reload_from_disk(&target)?;
    Ok(config::get_config_source_info())
}

async fn save(body: Bytes) -> Response {
    let body = match read_body(&body) {
        Ok(Some(b)) => b,
        Ok(None) => return fail("Тело запроса пусто"),
        Err(r) => return r,
    };
    let result = tokio::task::spawn_blocking(move || save_config_request(body)).await;
    match result {
        Ok(Ok(info)) => {
            let info = serde_json::to_value(info).unwrap_or(Value::Null);
            config_json(json!({
                "ok": true,
                "path": info["path"],
                "format": info["format"],
                "lastModifiedUtc": info["lastModifiedUtc"],
                "message": "Конфигурация сохранена. Изменения применятся автоматически.",
            }))
        }
        Ok(Err(e)) => fail(&e),
        Err(e) => fail(&e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_parsing() {
        assert!(parse_request_body("").unwrap().is_none());
        assert!(parse_request_body("[1]").unwrap().is_none());
        assert!(parse_request_body("{bad").is_err());
        let b = parse_request_body(r#"{"content":"a: 1","format":"yaml","data":[1]}"#)
            .unwrap()
            .unwrap();
        assert_eq!(b.content.as_deref(), Some("a: 1"));
        assert_eq!(b.format.as_deref(), Some("yaml"));
        assert!(b.data.is_none());
    }

    #[test]
    fn revision_accounts_for_external_edits_and_changes_at_the_same_timestamp() {
        let data = json!({ "logFdbMaxFiles": 10 });
        let info = json!({ "lastModifiedUtc": "2026-12-01T10:00:00Z" });
        let before = revision(&info, &data);
        assert_eq!(before, revision(&info, &data));
        assert_ne!(before, revision(&info, &json!({ "logFdbMaxFiles": 11 })));
        assert_ne!(
            before,
            revision(&json!({ "lastModifiedUtc": "2026-12-01T10:01:00Z" }), &data)
        );

        let body = parse_request_body(r#"{"data": {}, "expectedRevision": "old"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(body.expected_revision.as_deref(), Some("old"));
        assert!(check_revision("old", &data).is_err());
    }

    #[test]
    fn merge_patches_objects_and_replaces_the_rest() {
        let mut base = json!({ "a": 1, "admin": { "path": "/x", "token": "t" }, "list": [1, 2] });
        deep_merge(
            &mut base,
            &json!({ "a": 2, "admin": { "path": "/y" }, "list": [3], "new": true }),
        );
        assert_eq!(
            base,
            json!({ "a": 2, "admin": { "path": "/y", "token": "t" }, "list": [3], "new": true })
        );
        let b = parse_request_body(r#"{"data":{"opensync":false},"merge":true}"#)
            .unwrap()
            .unwrap();
        assert!(b.merge);
        let merged = resolve_payload(&b).unwrap();
        assert_eq!(merged["opensync"], false);
        assert!(
            merged.get("listenport").is_some(),
            "the rest of the config is kept"
        );
    }

    #[test]
    fn resolve_requires_data_or_content() {
        let b = ConfigSaveRequest::default();
        assert_eq!(resolve_payload(&b).unwrap_err(), "Укажите data или content");
    }

    #[test]
    fn prepare_rejects_invalid() {
        for field in ["invalid address", "127.0.0.1:9117"] {
            let error = prepare(&json!({"listenip": field})).unwrap_err();
            assert!(error.starts_with("listenip:"), "{error}");
        }
        assert_eq!(
            prepare(&json!({"tracksmod": 5})).unwrap_err(),
            "tracksmod: допустимы только 0 или 1"
        );
        assert_eq!(prepare(&json!({"tracksmod": 1})).unwrap()["tracksmod"], 1);
    }

    #[test]
    fn prepare_validates_tracker_addresses_and_preserves_feed_mode() {
        let host = crab_trackers_a::kinozal::ALTERNATE_HOST;
        let saved = prepare(&json!({
            "kinozal": { "host": format!("{host}/"), "feedUrl": "", "cookie": "test-cookie" },
            "Rutor": { "alias": "https://other.test/path/" },
        }))
        .unwrap();
        assert_eq!(saved["Kinozal"]["host"], host);
        assert_eq!(saved["Kinozal"]["feedUrl"], "");
        assert_eq!(saved["Kinozal"]["cookie"], "test-cookie");
        assert_eq!(saved["Rutor"]["alias"], "https://other.test/path");

        let wrong_feed = json!({
            "Kinozal": { "host": host, "feedUrl": "https://kinozal.guru/rss.xml" }
        });
        let error = prepare(&wrong_feed).unwrap_err();
        assert!(error.starts_with("Kinozal.feedUrl:"), "{error}");
        for (name, field) in [("Kinozal", "host"), ("Anistar", "alias"), ("Rutor", "host")] {
            let data = json!({ (name): { (field): "https://private:secret@example.test" } });
            let error = prepare(&data).unwrap_err();
            assert!(error.starts_with(&format!("{name}.{field}:")), "{error}");
            assert!(!error.contains("secret"));
        }
    }
}
