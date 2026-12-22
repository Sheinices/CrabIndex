// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! An HTTP rate limit applies to the whole site, including panel checks.
//! It is independent of the daily quota for individual hashes.

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::net::cf;
use crab_core::net::http::retry_deadline;
use crab_core::trackers::login_status;
use reqwest::header::{HeaderMap, RETRY_AFTER};

pub(super) use cf::retry_at;

/// Checking during browser backoff must not turn a pending verification
/// into a credential error. An explicit site deadline takes precedence.
pub(super) fn ensure_ready(url: &str) -> Result<(), String> {
    let Some(until) = retry_at(url) else {
        return Ok(());
    };
    let reason = format!("source paused until {until}");
    if !cf::site_paused(url)
        && login_status::get(super::TRACKER_NAME).is_some_and(|s| s.verification_pending)
    {
        return Err(format!("{} ({reason})", login_status::SITE_VERIFICATION));
    }
    Err(reason)
}

pub(super) fn note_limit(url: &str, status: u16, headers: &HeaderMap) -> Option<String> {
    let retry = headers.get(RETRY_AFTER);
    if status != 429 && retry.is_none() {
        return None;
    }
    let until = retry
        .and_then(|v| v.to_str().ok())
        .and_then(|s| retry_deadline(s, Utc::now()));
    Some(pause(url, status, until))
}

pub(super) fn pause(url: &str, status: u16, retry: Option<DateTime<Utc>>) -> String {
    let fallback = Utc::now() + TimeDelta::minutes(5);
    let until = cf::defer_site(url, retry.unwrap_or(fallback).max(fallback));
    format!("HTTP {status}, source paused until {until}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_supports_seconds_and_dates_and_is_scoped_to_the_origin() {
        let now = Utc::now();
        assert_eq!(retry_deadline("7200", now), Some(now + TimeDelta::hours(2)));
        let date = "Tue, 22 Dec 2026 12:00:00 GMT";
        let earlier = DateTime::parse_from_rfc3339("2026-12-22T09:00:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(
            retry_deadline(date, earlier),
            Some(earlier + TimeDelta::hours(3))
        );
        assert!(retry_deadline("invalid", now).is_none());
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7200".parse().unwrap());
        note_limit("https://limited.test/login", 503, &headers).unwrap();
        note_limit("https://limited.test/browse", 429, &HeaderMap::new()).unwrap();
        assert!(retry_at("https://limited.test/details").unwrap() >= now + TimeDelta::hours(2));
        assert!(retry_at("https://other.test/details").is_none());
    }
}
