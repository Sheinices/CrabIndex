// SPDX-License-Identifier: AGPL-3.0-or-later

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::header::RETRY_AFTER;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::{parser, TRACKER_NAME};
use crab_core::net;
use crab_core::parsing::parser_log;
use crab_core::trackers::{self, cycle, parse_status, Cancelled};

const PAUSE_FILE: &str = "Data/temp/megapeer-source-pause.json";
const DELAYS_MS: [u64; 3] = [30_000, 60_000, 90_000];
static DELAY_INDEX: AtomicUsize = AtomicUsize::new(0);
static BROWSE_LOCK: Semaphore = Semaphore::const_new(1);
static PAUSE: Lazy<Mutex<Option<SourcePause>>> =
    Lazy::new(|| Mutex::new(trackers::read_json_file::<Option<SourcePause>>(PAUSE_FILE).flatten()));

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourcePause {
    origin: String,
    status: u16,
    code: Option<u16>,
    pub until: DateTime<Utc>,
}

impl SourcePause {
    pub fn reason(&self) -> String {
        match self.code {
            Some(code) => format!("HTTP {} (Cloudflare {code})", self.status),
            None => format!("HTTP {}", self.status),
        }
    }
}

impl fmt::Display for SourcePause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "source {}, next attempt after {}",
            self.reason(),
            self.until
        )
    }
}

/// Keep the dashboard incident open until a listing from this origin succeeds.
pub fn last_refusal(source: &str) -> Option<SourcePause> {
    let pause = PAUSE.lock().clone()?;
    let origin = url::Url::parse(source).ok()?.origin().ascii_serialization();
    (pause.origin == origin).then_some(pause)
}

fn save_pause(pause: Option<SourcePause>) {
    if let Err(error) = cycle::write_json_atomic(PAUSE_FILE, &pause) {
        parser_log::write(
            TRACKER_NAME,
            format!("Could not save source pause: {error}"),
        );
    }
    *PAUSE.lock() = pause;
}

enum BrowseResponse {
    Listing(String),
    Pause(SourcePause),
    InvalidPage(u16),
}

fn retry_at(value: Option<&str>, status: u16, now: DateTime<Utc>) -> DateTime<Utc> {
    if let Some(value) = value.map(str::trim) {
        let delay = value
            .parse::<u64>()
            .ok()
            .and_then(|seconds| TimeDelta::from_std(Duration::from_secs(seconds)).ok());
        if let Some(until) = delay.and_then(|delay| now.checked_add_signed(delay)) {
            return until;
        }
        if let Ok(date) = DateTime::parse_from_rfc2822(value) {
            return date.to_utc().max(now);
        }
    }
    let minutes = if matches!(status, 429 | 503) { 15 } else { 60 };
    now + TimeDelta::minutes(minutes)
}

async fn read(url: &url::Url, origin: &str) -> anyhow::Result<BrowseResponse> {
    let client = net::raw_client(url.as_str(), crab_core::conf().Megapeer.useproxy, true)
        .ok_or_else(|| anyhow::anyhow!("could not initialize the HTTP client"))?;
    let response = client
        .get(url.clone())
        .header(
            reqwest::header::USER_AGENT,
            concat!("CrabIndex/", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status().as_u16();
    if matches!(status, 401 | 403 | 429 | 451 | 503) {
        let retry = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        let until = retry_at(retry, status, Utc::now());
        let body = net::http::read_body(response, 4096)
            .await
            .unwrap_or_default();
        let code = std::str::from_utf8(&body)
            .ok()
            .and_then(|text| text.trim().strip_prefix("error code: "))
            .and_then(|number| number.parse().ok());
        return Ok(BrowseResponse::Pause(SourcePause {
            origin: origin.to_owned(),
            status,
            code,
            until,
        }));
    }
    if status == 200 {
        if let Some(bytes) = net::http::read_body(response, 0).await {
            let (html, _, _) = net::cp1251().decode(&bytes);
            if parser::looks_like_browse_page(&html) {
                return Ok(BrowseResponse::Listing(html.into_owned()));
            }
        }
    }
    Ok(BrowseResponse::InvalidPage(status))
}

/// Read a listing at the tracker's normal pace. A host refusal stops the current job;
/// waiting callers observe the same deadline without counting another page failure.
pub async fn get_megapeer_browse_page(
    url: &str,
    cat: &str,
    ct: &CancellationToken,
) -> anyhow::Result<Option<String>> {
    let url = url::Url::parse(url)?;
    let origin = url.origin().ascii_serialization();
    let _permit = tokio::select! {
        biased;
        _ = ct.cancelled() => return Err(Cancelled.into()),
        permit = BROWSE_LOCK.acquire() => permit?,
    };
    if let Some(pause) = PAUSE
        .lock()
        .as_ref()
        .filter(|p| p.origin == origin && p.until > Utc::now())
    {
        anyhow::bail!("{pause}");
    }

    for attempt in 1..=3 {
        let index = DELAY_INDEX.fetch_add(1, Ordering::Relaxed) % DELAYS_MS.len();
        trackers::sleep(DELAYS_MS[index], ct).await?;
        let result = tokio::select! {
            biased;
            _ = ct.cancelled() => return Err(Cancelled.into()),
            result = read(&url, &origin) => result,
        };
        trackers::check(ct)?;
        match result {
            Ok(BrowseResponse::Listing(html)) => {
                parse_status::record(TRACKER_NAME, true);
                if PAUSE
                    .lock()
                    .as_ref()
                    .is_some_and(|pause| pause.origin == origin)
                {
                    save_pause(None);
                }
                return Ok(Some(html));
            }
            Ok(BrowseResponse::Pause(pause)) => {
                parse_status::record(TRACKER_NAME, false);
                save_pause(Some(pause.clone()));
                parser_log::write(TRACKER_NAME, format!("Category {cat}: {pause}"));
                anyhow::bail!("{pause}");
            }
            Ok(BrowseResponse::InvalidPage(status)) => {
                parser_log::write(
                    TRACKER_NAME,
                    format!("Category {cat}: invalid listing (HTTP {status}), attempt {attempt}/3"),
                );
            }
            Err(error) => {
                parser_log::write(
                    TRACKER_NAME,
                    format!("Category {cat}: {error}, attempt {attempt}/3"),
                );
                if attempt == 3 {
                    parse_status::record(TRACKER_NAME, false);
                    return Err(error);
                }
            }
        }
    }
    parse_status::record(TRACKER_NAME, false);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honors_retry_after_and_uses_a_longer_pause_for_denied_access() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .to_utc();
        let expected = now + TimeDelta::minutes(2);
        assert_eq!(retry_at(Some("120"), 429, now), expected);
        assert_eq!(
            retry_at(Some("Tue, 01 Dec 2026 10:02:00 GMT"), 503, now),
            expected
        );
        assert_eq!(retry_at(None, 403, now), now + TimeDelta::hours(1));
        assert_eq!(
            retry_at(Some("bad value"), 429, now),
            now + TimeDelta::minutes(15)
        );
    }
}
