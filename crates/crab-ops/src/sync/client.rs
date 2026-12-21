// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! All three sync workers share the request budget and the host's Retry-After.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::AppOptions;
use crab_core::log::{self, cat};
use crab_core::net;
use crab_core::trackers::{self, cycle, Cancelled};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::header::{RETRY_AFTER, USER_AGENT};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{cron, keys, peers};

// Leave headroom under the default WAF limit of 300 requests per minute per IP.
const INTERVAL: Duration = Duration::from_millis(250);
const PAUSE_PATH: &str = "Data/temp/sync_retry.json";
static LAST_REQUEST: tokio::sync::Mutex<Option<Instant>> = tokio::sync::Mutex::const_new(None);
static PAUSE: Lazy<Mutex<Option<Pause>>> =
    Lazy::new(|| Mutex::new(trackers::read_json_file(PAUSE_PATH)));

#[derive(Clone, Deserialize, Serialize)]
struct Pause {
    origin: String,
    status: u16,
    until: DateTime<Utc>,
}

impl Pause {
    fn error(&self) -> anyhow::Error {
        anyhow!("HTTP {}, sync paused until {}", self.status, self.until)
    }
}

fn origin(base: &str) -> Result<String> {
    let url = Url::parse(base.trim())?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("invalid syncapi scheme");
    }
    // Never persist the configured URL's credentials, path or query.
    Ok(url.origin().ascii_serialization())
}

fn active_pause(origin: &str) -> Option<Pause> {
    PAUSE
        .lock()
        .as_ref()
        .filter(|p| p.origin == origin && p.until > Utc::now())
        .cloned()
}

pub(super) fn remaining(syncapi: &str) -> Option<Duration> {
    let pause = active_pause(&origin(syncapi).ok()?)?;
    (pause.until - Utc::now()).to_std().ok()
}

fn retry_at(status: u16, header: Option<&str>, now: DateTime<Utc>) -> DateTime<Utc> {
    if let Some(value) = header.map(str::trim) {
        let seconds = value.parse::<i64>().ok().and_then(TimeDelta::try_seconds);
        let date = seconds
            .and_then(|delay| now.checked_add_signed(delay))
            .or_else(|| DateTime::parse_from_rfc2822(value).ok().map(|d| d.to_utc()));
        if let Some(until) = date.filter(|&d| d > now) {
            return until;
        }
    }
    // A rate-limit ban lasts 15 minutes by default. Never loop on a stale/invalid header.
    now + TimeDelta::minutes(if matches!(status, 403 | 429) { 15 } else { 1 })
}

pub(super) struct Client<'a> {
    base: &'a str,
    origin: String,
    key: Option<&'a str>,
    ct: &'a CancellationToken,
}

impl<'a> Client<'a> {
    pub(super) fn new(
        syncapi: &'a str,
        c: &'a AppOptions,
        ct: &'a CancellationToken,
    ) -> Result<Self> {
        Ok(Self {
            base: syncapi.trim().trim_end_matches('/'),
            origin: origin(syncapi)?,
            key: c
                .syncKey
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty()),
            ct,
        })
    }

    pub(super) async fn conf(&self) -> Result<serde_json::Value> {
        self.get("/sync/conf", 15, 0).await
    }

    pub(super) async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        timeout: u64,
        max: usize,
    ) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.ct.cancelled() => Err(Cancelled.into()),
            result = self.request(path, timeout, max) => result,
        }
    }

    async fn request<T: DeserializeOwned>(
        &self,
        path: &str,
        timeout: u64,
        max: usize,
    ) -> Result<T> {
        // Hold the lane until headers arrive. A queued worker must see a refusal before
        // it gets a chance to send anything, even when both were started simultaneously.
        let mut last = LAST_REQUEST.lock().await;
        if let Some(pause) = active_pause(&self.origin) {
            return Err(pause.error());
        }
        if let Some(start) = *last {
            tokio::time::sleep(INTERVAL.saturating_sub(start.elapsed())).await;
        }

        // Inspect the first response directly. Generic tracker requests can retry a
        // 403 or 503 through another proxy before returning control to the caller.
        let url = format!("{}{path}", self.base);
        let client =
            net::raw_client(&url, false, true).ok_or_else(|| anyhow!("sync client unavailable"))?;
        let mut request = client
            .get(url)
            .timeout(Duration::from_secs(timeout))
            .header(USER_AGENT, net::USER_AGENT)
            .header(peers::VERSION_HEADER, crab_core::hooks::app_version());
        if let Some(key) = self.key {
            request = request.header(keys::KEY_HEADER, key);
        }
        if path == "/sync/conf" {
            request = request.header(peers::STATUS_HEADER, cron::status_summary());
        }
        *last = Some(Instant::now());
        let response = request.send().await.map_err(|e| e.without_url())?;
        let status = response.status().as_u16();
        if status != 200 {
            let retry = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok());
            if matches!(status, 401 | 403 | 429 | 500..=599) || retry.is_some() {
                let pause = Pause {
                    origin: self.origin.clone(),
                    status,
                    until: retry_at(status, retry, Utc::now()),
                };
                *PAUSE.lock() = Some(pause.clone());
                if let Err(e) = cycle::write_json_atomic(PAUSE_PATH, &pause) {
                    log::warn(cat::SYNC, format!("could not save sync pause: {e}"));
                }
                return Err(pause.error());
            }
            bail!("sync request failed: HTTP {status}");
        }
        drop(last);
        let body = net::http::read_body(response, max)
            .await
            .ok_or_else(|| anyhow!("sync response incomplete or too large"))?;
        Ok(serde_json::from_slice(&body)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates_and_handles_bad_headers() {
        let now = DateTime::parse_from_rfc3339("2026-12-21T02:00:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(
            retry_at(429, Some(" 32 "), now),
            now + TimeDelta::seconds(32)
        );
        assert_eq!(
            retry_at(503, Some("Mon, 21 Dec 2026 02:05:10 GMT"), now),
            now + TimeDelta::seconds(310)
        );
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("-5"),
            Some("9223372036854775807"),
            Some("Sun, 20 Dec 2026 10:00:00 GMT"),
        ] {
            assert_eq!(retry_at(429, value, now), now + TimeDelta::minutes(15));
            assert_eq!(retry_at(403, value, now), now + TimeDelta::minutes(15));
            assert_eq!(retry_at(503, value, now), now + TimeDelta::minutes(1));
        }
    }

    #[test]
    fn pause_identity_excludes_secrets_and_distinguishes_ports() {
        let host = origin(" https://user:pass@EXAMPLE.test:443/path?token=test ").unwrap();
        assert_eq!(host, "https://example.test");
        assert_ne!(host, origin("https://example.test:8080").unwrap());
        assert!(origin("file:///data").is_err());
    }

    #[tokio::test]
    async fn shutdown_cancels_a_worker_waiting_for_another_response() {
        let _busy = LAST_REQUEST.lock().await;
        let options = AppOptions::default();
        let ct = CancellationToken::new();
        let client = Client::new("http://127.0.0.1", &options, &ct).unwrap();
        let request = client.conf();
        tokio::pin!(request);
        tokio::select! {
            biased;
            _ = &mut request => panic!("request bypassed the queue"),
            _ = tokio::task::yield_now() => {}
        }
        ct.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .expect("shutdown must not wait for the other worker")
            .unwrap_err();
        assert!(error.is::<Cancelled>());
    }
}
