// SPDX-License-Identifier: AGPL-3.0-or-later

//! All jobs share one anonymous request stream and the same retry deadline.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use crab_core::net;
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, cycle, parse_status, Cancelled};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::header::{REFERER, RETRY_AFTER, USER_AGENT};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::{parse_delay, TRACKER};

const PAUSE_PATH: &str = "Data/temp/anibelka-source-pause.json";
static REQUEST: Semaphore = Semaphore::const_new(1);
static PAUSE: Lazy<Mutex<Option<SourcePause>>> =
    Lazy::new(|| Mutex::new(trackers::read_json_file::<Option<SourcePause>>(PAUSE_PATH).flatten()));

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourcePause {
    origin: String,
    status: Option<u16>,
    database_error: bool,
    pub until: DateTime<Utc>,
}

impl SourcePause {
    pub fn reason(&self) -> String {
        match self.status {
            Some(code) if self.database_error => format!("HTTP {code} (phpBB SQL error)"),
            Some(code) => format!("HTTP {code}"),
            None => "network error".into(),
        }
    }

    fn error(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "source {}, next attempt after {}",
            self.reason(),
            self.until
        )
    }
}

/// Keep the incident visible until this forum responds successfully.
pub fn last_refusal(host: &str) -> Option<SourcePause> {
    let origin = url::Url::parse(host).ok()?.origin().ascii_serialization();
    PAUSE.lock().clone().filter(|p| p.origin == origin)
}

fn save(pause: Option<SourcePause>) {
    let mut current = PAUSE.lock();
    if pause.is_none() && current.as_ref().is_some_and(|p| p.until > Utc::now()) {
        return;
    }
    if let Err(error) = cycle::write_json_atomic(PAUSE_PATH, &pause) {
        parser_log::write(TRACKER, format!("Could not save source pause: {error}"));
    }
    *current = pause;
}

pub(super) fn confirm_listing(url: &str) {
    if last_refusal(url).is_some() {
        save(None);
    }
}

fn retry_time(value: Option<&str>, now: DateTime<Utc>) -> DateTime<Utc> {
    if let Some(value) = value.map(str::trim) {
        if let Some(until) = value
            .parse::<u64>()
            .ok()
            .and_then(|s| TimeDelta::from_std(Duration::from_secs(s)).ok())
            .and_then(|d| now.checked_add_signed(d))
        {
            return until;
        }
        if let Ok(date) = DateTime::parse_from_rfc2822(value) {
            return date.to_utc().max(now);
        }
    }
    now + TimeDelta::minutes(15)
}

fn database_error(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&body[..body.len().min(16_384)]);
    text.contains("SQL ERROR")
        && (text.contains("General Error") || text.contains("marked as crashed"))
}

async fn read(url: &url::Url, referer: Option<&str>) -> Result<Option<Vec<u8>>, SourcePause> {
    let mut pause = SourcePause {
        origin: url.origin().ascii_serialization(),
        status: None,
        database_error: false,
        until: retry_time(None, Utc::now()),
    };
    let client = net::raw_client(url.as_str(), crab_core::conf().Anibelka.useproxy, true)
        .ok_or_else(|| pause.clone())?;
    let mut request = client
        .get(url.clone())
        .header(USER_AGENT, net::http::USER_AGENT)
        .timeout(Duration::from_secs(30));
    if let Some(referer) = referer {
        request = request.header(REFERER, referer);
    }
    let response = request.send().await.map_err(|_| pause.clone())?;
    let status = response.status().as_u16();
    let retry = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok());
    pause.until = retry_time(retry, Utc::now());
    pause.status = Some(status);

    let refused =
        matches!(status, 401 | 403 | 429 | 451 | 500..=599) || (status != 200 && retry.is_some());
    let body = net::http::read_body(response, if status == 200 { 0 } else { 16_384 }).await;
    // phpBB may deliver its database exception as a normal HTML page.
    pause.database_error = body.as_deref().is_some_and(database_error);
    if refused || pause.database_error {
        return Err(pause);
    }
    Ok(body.filter(|b| status == 200 && !b.is_empty()))
}

pub(super) async fn get(
    url: &str,
    referer: Option<&str>,
    ct: &CancellationToken,
) -> anyhow::Result<Option<Vec<u8>>> {
    let _permit = tokio::select! {
        biased;
        _ = ct.cancelled() => return Err(Cancelled.into()),
        permit = REQUEST.acquire() => permit?,
    };
    if let Some(pause) = last_refusal(url).filter(|p| p.until > Utc::now()) {
        return Err(pause.error());
    }

    if let Some(until) = net::cf::retry_at(url) {
        anyhow::bail!("source paused until {until}");
    }
    let url = url::Url::parse(url)?;
    trackers::throttle(TRACKER, parse_delay(), ct).await?;
    let result = tokio::select! {
        biased;
        _ = ct.cancelled() => return Err(Cancelled.into()),
        result = read(&url, referer) => result,
    };
    trackers::note_request(TRACKER);
    match result {
        Ok(body) => Ok(body),
        Err(pause) => {
            let error = pause.error();
            parse_status::record(TRACKER, false);
            save(Some(pause));
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_supports_seconds_http_dates_and_invalid_input() {
        let now = DateTime::parse_from_rfc2822("Mon, 14 Dec 2026 01:00:00 GMT")
            .unwrap()
            .to_utc();
        let expected = now + TimeDelta::minutes(2);
        assert_eq!(retry_time(Some("120"), now), expected);
        assert_eq!(
            retry_time(Some("Mon, 14 Dec 2026 01:02:00 GMT"), now),
            expected
        );
        for value in [None, Some("invalid"), Some("18446744073709551615")] {
            assert_eq!(retry_time(value, now), now + TimeDelta::minutes(15));
        }
    }
}
