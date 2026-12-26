// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! An HTTP rate limit applies to the whole site, including panel checks.
//! It is independent of the daily quota for individual hashes.

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::net::cf;
use crab_core::net::http::retry_deadline;
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, cycle, login_status};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde::{Deserialize, Serialize};

use super::TRACKER_NAME;

const PATH: &str = "Data/temp/kinozal-site-pause.json";

#[derive(Deserialize, Serialize)]
struct SitePause {
    origin: String,
    until: DateTime<Utc>,
}

pub(super) fn origin(url: &str) -> Option<String> {
    Some(url::Url::parse(url).ok()?.origin().ascii_serialization())
}

// Restore only an explicit HTTP deadline. A browser cooldown must never
// prevent the public RSS feed from recording newly published IDs.
static SITE_PAUSE: Lazy<Mutex<()>> = Lazy::new(|| {
    if let Some(pause) = trackers::read_json_file::<SitePause>(PATH) {
        let host = &crab_core::conf().Kinozal.host;
        if pause.until > Utc::now() && origin(host).as_ref() == Some(&pause.origin) {
            cf::defer_site(host, pause.until);
        }
    }
    Mutex::new(())
});

pub(super) fn retry_at(url: &str) -> Option<DateTime<Utc>> {
    Lazy::force(&SITE_PAUSE);
    cf::retry_at(url)
}

pub(super) fn site_paused(url: &str) -> bool {
    Lazy::force(&SITE_PAUSE);
    cf::site_paused(url)
}

/// Checking during browser backoff must not turn a pending verification
/// into a credential error. An explicit site deadline takes precedence.
pub(super) fn ensure_ready(url: &str) -> Result<(), String> {
    let Some(until) = retry_at(url) else {
        return Ok(());
    };
    let reason = format!("source paused until {until}");
    if !site_paused(url) && login_status::get(TRACKER_NAME).is_some_and(|s| s.verification_pending)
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
    let _guard = SITE_PAUSE.lock();
    let fallback = Utc::now() + TimeDelta::minutes(5);
    let until = cf::defer_site(url, retry.unwrap_or(fallback).max(fallback));
    let active = origin(&crab_core::conf().Kinozal.host);
    if let Some(origin) = origin(url).filter(|site| Some(site) == active.as_ref()) {
        if let Err(error) = cycle::write_json_atomic(PATH, &SitePause { origin, until }) {
            parser_log::write(TRACKER_NAME, format!("Could not save site pause: {error}"));
        }
    }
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
