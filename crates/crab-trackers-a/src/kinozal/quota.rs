// SPDX-License-Identifier: AGPL-3.0-or-later

//! The site reports a daily allowance, without a reset timestamp. Only the
//! regular listing can try first after a pause. Never persist account data.

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, cycle};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::TRACKER_NAME;

const PATH: &str = "Data/temp/kinozal-quota.json";
static CURRENT: Lazy<Mutex<Option<Quota>>> =
    Lazy::new(|| Mutex::new(trackers::read_json_file::<Option<Quota>>(PATH).flatten()));

#[derive(Clone, Deserialize, Serialize)]
pub struct Quota {
    origin: String,
    pub limit: u32,
    pub until: DateTime<Utc>,
}

impl Quota {
    fn new(host: &str, limit: u32, now: DateTime<Utc>) -> Self {
        Self {
            origin: origin(host).unwrap_or_default(),
            limit,
            until: now + TimeDelta::hours(1),
        }
    }

    pub(super) fn deadline(&self, archive: bool) -> DateTime<Utc> {
        if archive {
            // Give the scheduled parse the first opportunity to obtain new
            // hashes. Archive-only installations can resume independently.
            self.until + TimeDelta::hours(23)
        } else {
            self.until
        }
    }

    fn message(&self, archive: bool) -> String {
        format!(
            "kind=daily-limit limit={} retryAfter={}",
            self.limit,
            self.deadline(archive).to_rfc3339()
        )
    }
}

fn origin(host: &str) -> Option<String> {
    Some(url::Url::parse(host).ok()?.origin().ascii_serialization())
}

pub fn last_quota(host: &str) -> Option<Quota> {
    let origin = origin(host)?;
    CURRENT.lock().clone().filter(|q| q.origin == origin)
}

pub(super) fn blocked(host: &str, archive: bool) -> Option<String> {
    last_quota(host)
        .filter(|q| q.deadline(archive) > Utc::now())
        .map(|q| q.message(archive))
}

fn save(current: &mut Option<Quota>, value: Option<Quota>) {
    if let Err(error) = cycle::write_json_atomic(PATH, &value) {
        parser_log::write(TRACKER_NAME, format!("Could not save hash quota: {error}"));
    }
    *current = value;
}

pub(super) fn pause(host: &str, limit: u32) -> String {
    let quota = Quota::new(host, limit, Utc::now());
    let message = quota.message(false);
    save(&mut CURRENT.lock(), Some(quota));
    message
}

pub(super) fn recovered(host: &str) {
    let mut current = CURRENT.lock();
    if current.as_ref().is_some_and(|q| {
        q.until <= Utc::now() && origin(host).as_deref() == Some(q.origin.as_str())
    }) {
        save(&mut current, None);
        parser_log::write(TRACKER_NAME, "Hash quota available again");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_preserves_fresh_priority_without_storing_authentication() {
        let now = Utc::now();
        let quota = Quota::new("https://example.org/path?key=private", 100, now);
        let json = serde_json::to_string(&Some(quota)).unwrap();
        assert!(!json.contains("private"));
        let restored = serde_json::from_str::<Option<Quota>>(&json)
            .unwrap()
            .unwrap();
        assert_eq!(restored.origin, "https://example.org");
        assert_eq!(restored.limit, 100);
        assert_eq!(restored.deadline(false), now + TimeDelta::hours(1));
        assert_eq!(restored.deadline(true), now + TimeDelta::days(1));
    }
}
