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
const RATE_LIMIT_MINUTES: [i64; 5] = [15, 30, 60, 120, 240];
const SUSTAINED_429: u32 = 4;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SitePause {
    origin: String,
    pub until: DateTime<Utc>,
    // Older checkpoints contain only the origin and the deadline.
    refused_at: Option<DateTime<Utc>>,
    pub status: Option<u16>,
    #[serde(default)]
    pub consecutive_429: u32,
    #[serde(default)]
    fresh_done: bool,
}

impl SitePause {
    fn next(
        previous: Option<&Self>,
        origin: String,
        status: u16,
        retry: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Self {
        let previous = previous.filter(|p| p.origin == origin);
        let consecutive_429 = if status == 429 {
            previous.map_or(1, |p| p.consecutive_429.saturating_add(1))
        } else {
            0
        };
        let minutes = if consecutive_429 > 0 {
            let index = (consecutive_429 as usize - 1).min(RATE_LIMIT_MINUTES.len() - 1);
            RATE_LIMIT_MINUTES[index]
        } else {
            5
        };
        let minimum = now + TimeDelta::minutes(minutes);
        Self {
            origin,
            until: retry.unwrap_or(minimum).max(minimum),
            refused_at: Some(now),
            status: Some(status),
            consecutive_429,
            fresh_done: false,
        }
    }

    fn fresh_until(&self, host: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let end = self.until.checked_add_signed(FRESH_INTERVAL)?;
        (!self.fresh_done
            && self.until <= now
            && now < end
            && origin(host).as_ref() == Some(&self.origin))
        .then_some(end)
    }

    fn pace_after_429(
        &self,
        previous: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        if self.status != Some(429) || self.until > now {
            return None;
        }
        // A long Retry-After can extend past the end of the paced period.
        // Use the time of refusal to tell whether it occurred during it.
        let already_paced = previous.is_some_and(|end| self.refused_at.unwrap_or(now) < end);
        if self.consecutive_429 < SUSTAINED_429 && !already_paced {
            return None;
        }
        self.until.checked_add_signed(TimeDelta::days(1))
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

/// The first scheduled parse might run after the archive reservation ended.
/// It still needs the mixed listing, without extending the reservation.
pub(super) fn needs_fresh(host: &str) -> bool {
    last_pause(host).is_some_and(|pause| !pause.fresh_done && pause.until <= Utc::now())
}

pub(super) fn fresh_finished(host: &str) {
    let mut current = SITE_PAUSE.lock();
    let Some(pause) = current.as_ref().filter(|p| {
        !p.fresh_done && p.until <= Utc::now() && origin(host).as_ref() == Some(&p.origin)
    }) else {
        return;
    };
    // A public feed or an all-cached batch releases the archive turn, but
    // cannot prove that the site is serving authenticated hashes again.
    let next = (pause.consecutive_429 > 0).then(|| SitePause {
        fresh_done: true,
        ..pause.clone()
    });
    save(&mut current, next);
}

pub(super) fn hash_received(host: &str) {
    let mut current = SITE_PAUSE.lock();
    // Never clear a newer refusal installed concurrently by a panel check.
    if current.as_ref().is_some_and(|p| {
        p.consecutive_429 > 0 && p.until <= Utc::now() && origin(host).as_ref() == Some(&p.origin)
    }) {
        save(&mut current, None);
    }
}

fn last_pause(host: &str) -> Option<SitePause> {
    let origin = origin(host)?;
    SITE_PAUSE
        .lock()
        .as_ref()
        .filter(|p| p.origin == origin)
        .cloned()
}

pub(super) fn active_http_pause(host: &str) -> Option<SitePause> {
    last_pause(host).filter(|p| p.until > Utc::now())
}

/// One successful hash clears the HTTP refusal. Keep the slower schedule
/// separately in the origin's queue so the next tick cannot immediately
/// spend a full batch again. A single isolated 429 keeps the normal budget.
pub(super) fn pacing_until(
    host: &str,
    previous: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let recovered = last_pause(host).and_then(|p| p.pace_after_429(previous, now));
    previous.max(recovered).filter(|end| *end > now)
}

/// The end of a 429 deadline permits a retry. Keep the overview warning
/// open between that deadline and the result of the next scheduled run.
pub fn last_http_refusal(host: &str) -> Option<(u16, DateTime<Utc>)> {
    let pause = last_pause(host)?;
    let status = pause.status?;
    (pause.until > Utc::now() || (status == 429 && !pause.fresh_done))
        .then_some((status, pause.until))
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
    let mut pause = SitePause::next(
        current.as_ref(),
        origin(url).unwrap_or_default(),
        status,
        retry,
        Utc::now(),
    );
    let until = cf::defer_site(url, pause.until);
    if origin(&crab_core::conf().Kinozal.host).as_ref() == Some(&pause.origin) {
        pause.until = until;
        save(&mut current, Some(pause));
    }
    format!("HTTP {status}, source paused until {until}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_429s_survive_restarts_and_never_shorten_retry_after() {
        let mut now = Utc::now();
        let mut previous = None;
        let site = "https://limited.test";
        for (index, minutes) in [15, 30, 60, 120, 240, 240].into_iter().enumerate() {
            let pause = SitePause::next(
                previous.as_ref(),
                site.into(),
                429,
                Some(now + TimeDelta::seconds(10)),
                now,
            );
            assert_eq!(pause.until, now + TimeDelta::minutes(minutes));
            assert_eq!(pause.consecutive_429, index as u32 + 1);
            now = pause.until;
            let saved = serde_json::to_vec(&pause).unwrap();
            previous = Some(serde_json::from_slice(&saved).unwrap());
        }
        let explicit = now + TimeDelta::hours(9);
        let limited = SitePause::next(previous.as_ref(), site.into(), 429, Some(explicit), now);
        assert_eq!(limited.until, explicit);
        let other = SitePause::next(
            previous.as_ref(),
            "https://elsewhere.test".into(),
            429,
            None,
            now,
        );
        assert_eq!(other.until, now + TimeDelta::minutes(15));
        assert_eq!(other.consecutive_429, 1);
        let busy = SitePause::next(previous.as_ref(), site.into(), 503, None, now);
        assert_eq!(busy.until, now + TimeDelta::minutes(5));
        assert_eq!(busy.consecutive_429, 0);
    }

    #[test]
    fn a_long_retry_after_can_outlast_the_previous_paced_period() {
        let host = "https://limited.test";
        let now = Utc::now();
        let deadline = now + TimeDelta::hours(4);
        let previous = Some(now + TimeDelta::minutes(5));
        let pause = SitePause::next(None, host.into(), 429, Some(deadline), now);
        assert_eq!(pause.pace_after_429(previous, now), None);
        assert_eq!(pause.pace_after_429(None, deadline), None);
        assert_eq!(pause.pace_after_429(Some(now), deadline), None);
        assert_eq!(
            pause.pace_after_429(previous, deadline),
            Some(deadline + TimeDelta::days(1))
        );
        let busy = SitePause::next(None, host.into(), 503, Some(deadline), now);
        assert_eq!(busy.pace_after_429(previous, deadline), None);
    }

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
        let pause: SitePause = serde_json::from_value(serde_json::json!({
            "origin": host,
            "until": until
        }))
        .unwrap();
        assert_eq!(pause.status, None);
        assert_eq!(pause.consecutive_429, 0);
        assert_eq!(pause.fresh_until(host, until - TimeDelta::seconds(1)), None);
        assert_eq!(pause.fresh_until(host, until), Some(until + FRESH_INTERVAL));
        assert_eq!(pause.fresh_until("https://other.test", until), None);
        assert_eq!(pause.fresh_until(host, until + FRESH_INTERVAL), None);
    }
}
