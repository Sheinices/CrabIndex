// SPDX-License-Identifier: AGPL-3.0-or-later

//! The HTML forum and the Atom service have independent request limits.

use std::collections::HashMap;

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::net::{self, Req};
use crab_core::parsing::parser_log;
use once_cell::sync::Lazy;
use parking_lot::Mutex;

use super::{feed, TRACKER_NAME};

pub(super) use crab_core::net::cf::retry_at;

#[derive(Clone, Copy)]
pub(super) struct TopicPause {
    pub status: u16,
    pub until: DateTime<Utc>,
}

static TOPICS: Lazy<Mutex<HashMap<String, TopicPause>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static LAST_FORBIDDEN: Mutex<Option<(String, DateTime<Utc>)>> = Mutex::new(None);

pub(super) fn topic_pause(url: &str) -> Option<TopicPause> {
    TOPICS
        .lock()
        .get(url)
        .copied()
        .filter(|p| p.until > Utc::now())
}

pub(super) enum ReadError {
    Topic(TopicPause),
    Forum,
    Failed(String),
}

pub(super) async fn get(host: &str, url: &str, req: &Req) -> Option<String> {
    read(host, url, req, false).await.ok()
}

pub(super) async fn topic(host: &str, url: &str, req: &Req) -> Result<String, ReadError> {
    read(host, url, req, true).await
}

// One restricted topic is not evidence that the forum is unavailable. Two
// consecutive refusals without an intervening successful topic stop the host.
fn repeated_forbidden(host: &str, status: u16) -> bool {
    let mut previous = LAST_FORBIDDEN.lock();
    if status == 200 {
        *previous = None;
        return false;
    }
    if status != 403 {
        return false;
    }
    let now = Utc::now();
    let recent = previous
        .as_ref()
        .is_some_and(|(source, at)| source == host && *at + TimeDelta::minutes(5) > now);
    *previous = Some((host.to_owned(), now));
    recent
}

async fn read(host: &str, url: &str, req: &Req, topic: bool) -> Result<String, ReadError> {
    // A concurrent metadata refresh may have hit a limit during the throttle.
    if retry_at(host).is_some() {
        return Err(ReadError::Forum);
    }
    let (body, response) = net::http::base_get(url, req).await;
    if req.cancel.as_ref().is_some_and(|ct| ct.is_cancelled()) {
        return Err(ReadError::Forum);
    }
    if response.verification_failed && retry_at(host).is_some() {
        return Err(ReadError::Forum);
    }
    let retry = response.header("retry-after");
    let status = response.status;
    let topic_response = topic && !response.verification_failed;
    let repeated = topic_response && repeated_forbidden(host, status);
    if topic_response
        && matches!(status, 403 | 404 | 410 | 451)
        && retry.is_none()
        && !repeated
        && !net::cf::is_challenge(status, &response.headers)
        && retry_at(host).is_none()
    {
        let now = Utc::now();
        let pause = TopicPause {
            status,
            until: now + TimeDelta::hours(1),
        };
        let mut topics = TOPICS.lock();
        topics.retain(|_, p| p.until > now);
        if topics.len() < 1024 {
            topics.insert(url.to_owned(), pause);
        }
        return Err(ReadError::Topic(pause));
    }
    if response.verification_failed || matches!(status, 401 | 403 | 429 | 451) || retry.is_some() {
        let until = feed::retry_time(retry.as_deref(), Utc::now());
        let until = net::cf::defer_site(host, until);
        let reason = if response.verification_failed {
            "verification unavailable".to_owned()
        } else {
            format!("HTTP {status}")
        };
        parser_log::write(
            TRACKER_NAME,
            format!("Forum {reason}, deferred until {until}"),
        );
        return Err(ReadError::Forum);
    }
    if retry_at(host).is_some() && body.is_none() {
        return Err(ReadError::Forum);
    }
    body.ok_or_else(|| {
        // base_get also returns a synthetic 500 when there was no HTTP response.
        if status == 500 && response.headers.is_empty() {
            ReadError::Failed("no response from forum".into())
        } else {
            ReadError::Failed(format!("HTTP {status} without a usable body"))
        }
    })
}
