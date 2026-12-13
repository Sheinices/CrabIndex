// SPDX-License-Identifier: AGPL-3.0-or-later

//! The HTML forum and the Atom service have independent request limits.

use chrono::{DateTime, Utc};
use crab_core::net::{self, Req};
use crab_core::parsing::parser_log;
use parking_lot::Mutex;

use super::{feed, TRACKER_NAME};

static RETRY: Mutex<Option<(String, DateTime<Utc>)>> = Mutex::new(None);

pub(super) fn retry_at(host: &str) -> Option<DateTime<Utc>> {
    let http = RETRY
        .lock()
        .as_ref()
        .filter(|(source, until)| source == host && *until > Utc::now())
        .map(|(_, until)| *until);
    http.max(net::cf::retry_at(host))
}

pub(super) async fn get(host: &str, url: &str, req: &Req) -> Option<String> {
    // A concurrent metadata refresh may have hit a limit during the throttle.
    if retry_at(host).is_some() {
        return None;
    }
    let (body, response) = net::http::base_get(url, req).await;
    let retry = response.header("retry-after");
    if matches!(response.status, 401 | 403 | 429) || retry.is_some() {
        let until = feed::retry_time(retry.as_deref(), Utc::now());
        let mut current = RETRY.lock();
        if current
            .as_ref()
            .is_none_or(|(source, time)| source != host || *time < until)
        {
            *current = Some((host.to_owned(), until));
        }
        drop(current);
        parser_log::write(
            TRACKER_NAME,
            format!("Forum HTTP {}, deferred until {until}", response.status),
        );
        return None;
    }
    body
}
