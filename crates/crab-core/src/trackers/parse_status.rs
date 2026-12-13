// SPDX-License-Identifier: AGPL-3.0-or-later

//! Outcomes of listing reads. An empty but valid listing is a successful read.
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

const PATH: &str = "Data/temp/parser-status.json";
pub const ALERT_AFTER_FAILURES: u32 = 3;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PageHealth {
    pub last_success: Option<DateTime<Utc>>,
    pub last_attempt: Option<DateTime<Utc>>,
    pub consecutive_failures: u32,
}

impl PageHealth {
    fn record(&mut self, success: bool, now: DateTime<Utc>) {
        self.last_attempt = Some(now);
        if success {
            self.last_success = Some(now);
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        }
    }
}

struct StatusStore {
    rows: BTreeMap<String, PageHealth>,
    dirty: bool,
}

static STATUS: Lazy<Mutex<StatusStore>> = Lazy::new(|| {
    Mutex::new(StatusStore {
        rows: super::read_json_file(PATH).unwrap_or_default(),
        dirty: false,
    })
});

/// Drop stale health signals on startup and config reload. Leave the crawl maps intact.
pub(super) fn clear_disabled(config: &crate::config::AppOptions) {
    {
        let mut status = STATUS.lock();
        let before = status.rows.len();
        status
            .rows
            .retain(|slug, _| !config.is_tracker_disabled(slug));
        status.dirty |= before != status.rows.len();
    }
    super::login_status::clear_disabled(config);
    flush();
}

pub fn record(tracker: &str, success: bool) {
    if super::is_tracker_disabled(tracker) {
        return;
    }
    let mut status = STATUS.lock();
    status
        .rows
        .entry(tracker.to_owned())
        .or_default()
        .record(success, Utc::now());
    status.dirty = true;
}

pub fn snapshot() -> BTreeMap<String, PageHealth> {
    STATUS.lock().rows.clone()
}

pub fn flush() {
    let mut status = STATUS.lock();
    if status.dirty {
        match super::cycle::write_json_atomic(PATH, &status.rows) {
            Ok(()) => status.dirty = false,
            Err(e) => crate::log::error(
                crate::log::cat::PARSER,
                format!("Saving parser status failed: {e}"),
            ),
        }
    }
}

/// Records early exits as failures, excluding explicitly cancelled jobs.
#[must_use]
pub struct ListingAttempt<'a> {
    tracker: &'static str,
    cancel: Option<&'a CancellationToken>,
    success: bool,
}

impl<'a> ListingAttempt<'a> {
    pub fn new(tracker: &'static str, cancel: Option<&'a CancellationToken>) -> Self {
        Self {
            tracker,
            cancel,
            success: false,
        }
    }

    pub fn finish(mut self, success: bool) {
        self.success = success;
    }
}

impl Drop for ListingAttempt<'_> {
    fn drop(&mut self) {
        if !self.cancel.is_some_and(CancellationToken::is_cancelled) {
            record(self.tracker, self.success);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_retain_the_last_good_page_and_recovery_clears_the_streak() {
        let mut row = PageHealth::default();
        let first = Utc::now();
        let next = first + chrono::Duration::hours(1);
        row.record(true, first);
        for _ in 0..ALERT_AFTER_FAILURES {
            row.record(false, next);
        }
        assert_eq!(row.last_success, Some(first));
        assert_eq!(row.last_attempt, Some(next));
        assert_eq!(row.consecutive_failures, ALERT_AFTER_FAILURES);
        row.record(true, next);
        assert_eq!(row.last_success, Some(next));
        assert_eq!(row.consecutive_failures, 0);
    }
}
