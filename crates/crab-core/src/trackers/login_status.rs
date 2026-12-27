// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Login state of trackers that need an account, for the admin panel and the health card.
//!
//! A tracker reports the outcome of every login attempt with [`report`]; trackers with a
//! login flow also register a checker ([`register_checker`]) so the panel's "check login"
//! button can run it on demand.

use crate::config::AppOptions;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Checkers return plain text. Keep the category stable when they append
/// a safe diagnostic or the time of the next permitted attempt.
pub const SITE_VERIFICATION: &str = "site verification unavailable";

fn is_site_verification(error: &str) -> bool {
    error
        .strip_prefix(SITE_VERIFICATION)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(" ("))
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LoginStatus {
    pub ok: bool,
    pub at: DateTime<Utc>,
    pub verification_pending: bool,
    /// Failure reason, empty when `ok`.
    pub error: String,
}

pub type CheckFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
pub type Checker = Arc<dyn Fn() -> CheckFuture + Send + Sync>;

struct Record {
    address: Option<(String, Option<String>)>,
    status: LoginStatus,
}

static STATUS: Lazy<DashMap<String, Record>> = Lazy::new(DashMap::new);
static CHECKERS: Lazy<DashMap<String, Checker>> = Lazy::new(DashMap::new);

fn key(tracker: &str) -> String {
    tracker.trim().to_ascii_lowercase()
}

fn address(config: &AppOptions, tracker: &str) -> Option<(String, Option<String>)> {
    let settings = config.tracker(tracker.trim())?;
    Some((settings.host.clone(), settings.alias.clone()))
}

pub(super) fn clear_disabled(config: &AppOptions) {
    STATUS.retain(|slug, record| {
        !config.is_tracker_disabled(slug) && record.address == address(config, slug)
    });
}

/// Record a login outcome (`Ok(())` or the failure reason).
pub fn report(tracker: &str, result: Result<(), String>) {
    report_for(tracker, &crate::conf(), result);
}

/// A request started before a reload cannot confirm a login on another site.
pub fn report_for(tracker: &str, config: &AppOptions, result: Result<(), String>) {
    let current = crate::conf();
    let source = address(config, tracker);
    if current.is_tracker_disabled(tracker) || source != address(&current, tracker) {
        return;
    }
    let (ok, error) = match result {
        Ok(()) => (true, String::new()),
        Err(e) => (false, e.trim().chars().take(300).collect()),
    };
    STATUS.insert(
        key(tracker),
        Record {
            address: source,
            status: LoginStatus {
                ok,
                at: Utc::now(),
                verification_pending: is_site_verification(&error),
                error,
            },
        },
    );
}

pub fn get(tracker: &str) -> Option<LoginStatus> {
    let current = address(&crate::conf(), tracker);
    STATUS
        .get(&key(tracker))
        .filter(|record| record.address == current)
        .map(|record| record.status.clone())
}

/// Register the on-demand login check of a tracker (runs the real login flow).
pub fn register_checker(tracker: &str, f: Checker) {
    CHECKERS.insert(key(tracker), f);
}

pub fn has_checker(tracker: &str) -> bool {
    CHECKERS.contains_key(&key(tracker))
}

/// Run the tracker's login check now; `None` when the tracker has no checker.
pub async fn check(tracker: &str) -> Option<Result<(), String>> {
    let f = CHECKERS.get(&key(tracker)).map(|c| c.clone())?;
    let config = crate::conf();
    if config.is_tracker_disabled(tracker) {
        return Some(Err(super::DISABLED_RESULT.into()));
    }
    let r = f().await;
    if address(&config, tracker) != address(&crate::conf(), tracker) {
        return Some(Err("tracker address changed during login check".into()));
    }
    report_for(tracker, &config, r.clone());
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_and_get() {
        report("Kinozal", Err("  bad password  ".into()));
        let s = get("kinozal").expect("status");
        assert!(!s.ok);
        assert_eq!(s.error, "bad password");
        report("kinozal", Ok(()));
        assert!(get("KINOZAL").expect("status").ok);
        assert!(get("nope").is_none());
    }

    #[tokio::test]
    async fn checker_runs_and_records() {
        register_checker(
            "demo",
            Arc::new(|| Box::pin(async { Err("no cookie".to_string()) })),
        );
        assert!(has_checker("demo"));
        assert_eq!(check("demo").await, Some(Err("no cookie".to_string())));
        assert_eq!(get("demo").map(|s| s.error), Some("no cookie".to_string()));
        assert_eq!(check("none").await, None);
    }

    #[test]
    fn verification_is_distinct_from_rejected_credentials_and_clears_on_success() {
        let tracker = "verification-test";
        for error in [
            SITE_VERIFICATION.to_owned(),
            format!("{SITE_VERIFICATION} (site challenge timed out) (retry after 12:00)"),
        ] {
            report(tracker, Err(error));
            let status = get(tracker).unwrap();
            assert!(!status.ok);
            assert!(status.verification_pending);
            assert_eq!(serde_json::json!(status)["verificationPending"], true);
        }
        report(tracker, Err("wrong password".into()));
        assert!(!get(tracker).unwrap().verification_pending);
        report(tracker, Ok(()));
        let status = get(tracker).unwrap();
        assert!(status.ok);
        assert!(!status.verification_pending);
    }
}
