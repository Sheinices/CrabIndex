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

use super::{FRESH_INTERVAL, TRACKER_NAME};

const PATH: &str = "Data/temp/kinozal-site-pause.json";

#[derive(Deserialize, Serialize)]
struct SitePause {
    origin: String,
    until: DateTime<Utc>,
}

impl SitePause {
    fn fresh_until(&self, host: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let end = self.until.checked_add_signed(FRESH_INTERVAL)?;
        (self.until <= now && now < end && origin(host).as_ref() == Some(&self.origin))
            .then_some(end)
    }
}

pub(super) fn origin(url: &str) -> Option<String> {
    Some(url::Url::parse(url).ok()?.origin().ascii_serialization())
}

// Restore only an explicit HTTP deadline. A browser cooldown must never
// prevent the public RSS feed from recording newly published IDs.
static SITE_PAUSE: Lazy<Mutex<Option<SitePause>>> = Lazy::new(|| {
    let saved = trackers::read_json_file::<Option<SitePause>>(PATH).flatten();
    if let Some(pause) = &saved {
        let host = &crab_core::conf().Kinozal.host;
        if pause.until > Utc::now() && origin(host).as_ref() == Some(&pause.origin) {
            cf::defer_site(host, pause.until);
        }
    }
    Mutex::new(saved)
});

fn save(current: &mut Option<SitePause>, value: Option<SitePause>) {
    if let Err(error) = cycle::write_json_atomic(PATH, &value) {
        parser_log::write(TRACKER_NAME, format!("Could not save site pause: {error}"));
    }
    *current = value;
}

/// Keep the first turn after an HTTP deadline for page zero. This deadline
/// applies only to archive work and must never extend the site's own pause.
pub(super) fn fresh_until(host: &str) -> Option<DateTime<Utc>> {
    SITE_PAUSE.lock().as_ref()?.fresh_until(host, Utc::now())
}

pub(super) fn fresh_finished(host: &str) {
    let mut current = SITE_PAUSE.lock();
    // A concurrent site check might already have recorded a newer refusal.
    if current
        .as_ref()
        .is_some_and(|p| p.fresh_until(host, Utc::now()).is_some())
    {
        save(&mut current, None);
    }
}

pub(super) fn retry_at(url: &str) -> Option<DateTime<Utc>> {
    Lazy::force(&SITE_PAUSE);
    cf::retry_at(url)
}

pub(super) fn site_paused(url: &str) -> bool {
    Lazy::force(&SITE_PAUSE);
    cf::site_paused(url)
}

/// Browser backoff survives a restart, while the last login result does not.
/// An explicit HTTP deadline still takes precedence over browser verification.
pub(super) fn ensure_ready(url: &str) -> Result<(), String> {
    let Some(until) = retry_at(url) else {
        return Ok(());
    };
    let reason = format!("source paused until {until}");
    if !site_paused(url) {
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
    let mut current = SITE_PAUSE.lock();
    let fallback = Utc::now() + TimeDelta::minutes(5);
    let until = cf::defer_site(url, retry.unwrap_or(fallback).max(fallback));
    let active = origin(&crab_core::conf().Kinozal.host);
    if let Some(origin) = origin(url).filter(|site| Some(site) == active.as_ref()) {
        save(&mut current, Some(SitePause { origin, until }));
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

    #[test]
    fn fresh_turn_is_bounded_by_the_original_http_deadline_and_origin() {
        let host = "https://example.test";
        let until = Utc::now();
        let pause = SitePause {
            origin: host.into(),
            until,
        };
        assert_eq!(pause.fresh_until(host, until - TimeDelta::seconds(1)), None);
        assert_eq!(pause.fresh_until(host, until), Some(until + FRESH_INTERVAL));
        assert_eq!(pause.fresh_until("https://other.test", until), None);
        assert_eq!(pause.fresh_until(host, until + FRESH_INTERVAL), None);
    }
}
