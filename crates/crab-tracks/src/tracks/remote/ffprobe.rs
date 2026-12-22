// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Both TorrServer and CrabServer can add torrents without a working ffprobe.
//! Only an explicit negative response disables a server. Older versions lack /ffp/status.

use super::{guarded, Cancelled, Outcome, TsClient};
use crate::tracks::logging;
use crab_core::log::Level;
use reqwest::Response;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const RECHECK: Duration = Duration::from_secs(60);
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Default)]
pub(super) struct ProbeStatus {
    pub missing: bool,
    pub crabserver: bool,
}

struct Check {
    status: ProbeStatus,
    until: Instant,
}

/// One check per server, shared by all five workers, including simultaneous first requests.
#[derive(Default)]
pub(super) struct Availability {
    last_check: Mutex<Option<Check>>,
}

// A reverse proxy may return an HTML error page. Never log the body or buffer it unboundedly.
async fn small_body(mut response: Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 4096 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

async fn small_json(response: Response) -> Option<Value> {
    serde_json::from_slice(&small_body(response).await?).ok()
}

pub(super) async fn binary_missing(response: Response) -> bool {
    small_json(response)
        .await
        .is_some_and(|body| body["error"] == "ffprobe binary not found")
}

fn crabserver_headers(response: &Response) -> bool {
    let headers = response.headers();
    headers
        .get(reqwest::header::SERVER)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"CrabServer"))
        || headers.contains_key("x-crabserver-version")
}

impl TsClient {
    // A reverse proxy can replace Server. /echo also identifies CrabServer in
    // player compatibility mode, where the version starts with a "1.2 " marker.
    async fn crabserver_echo(&self) -> Option<bool> {
        let response = self.get(format!("{}/echo", self.base)).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        if crabserver_headers(&response) {
            return Some(true);
        }
        let body = small_body(response).await?;
        let text = std::str::from_utf8(&body).ok()?.trim();
        let version = text.strip_prefix("1.2 ").unwrap_or(text);
        Some(version.starts_with("CrabServer "))
    }

    async fn status(&self) -> Option<ProbeStatus> {
        let response = self
            .get(format!("{}/ffp/status", self.base))
            .send()
            .await
            .ok()?;
        let mut crabserver = crabserver_headers(&response);
        let missing = response.status().is_success()
            && small_json(response)
                .await
                .is_some_and(|body| body["available"] == false);
        if !missing && !crabserver {
            crabserver = self.crabserver_echo().await.unwrap_or(false);
        }
        Some(ProbeStatus {
            missing,
            crabserver,
        })
    }

    pub(super) async fn probe_status(
        &self,
        token: &CancellationToken,
    ) -> Result<ProbeStatus, Cancelled> {
        let mut cached = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(Cancelled),
            cached = self.probe.last_check.lock() => cached,
        };
        if let Some(check) = cached.as_ref().filter(|check| check.until > Instant::now()) {
            return Ok(check.status);
        }

        let status = match guarded(token, STATUS_TIMEOUT, self.status()).await {
            Outcome::Cancelled => return Err(Cancelled),
            Outcome::Done(Some(status)) => status,
            Outcome::Done(None) | Outcome::Timeout => ProbeStatus::default(),
        };
        self.record_check(&mut cached, status, "/ffp/status");
        Ok(status)
    }

    pub(super) async fn report_missing_binary(&self) {
        let mut cached = self.probe.last_check.lock().await;
        let status = ProbeStatus {
            missing: true,
            crabserver: cached.as_ref().is_some_and(|c| c.status.crabserver),
        };
        self.record_check(&mut cached, status, "/ffp HTTP 404");
    }

    fn record_check(&self, cached: &mut Option<Check>, status: ProbeStatus, source: &str) {
        let now = Instant::now();
        if status.missing && !cached.as_ref().is_some_and(|c| c.status.missing) {
            let server = if status.crabserver {
                "CrabServer"
            } else {
                "Сервер"
            };
            // A tsuri can include credentials or a secret proxy path.
            let host = url::Url::parse(&self.base)
                .map(|url| url[url::Position::BeforeHost..url::Position::AfterPort].to_owned())
                .unwrap_or_default();
            logging::log(
                &format!(
                    "{server} {host} ({source}) не нашёл ffprobe. Установите ffmpeg в среде \
                     этого сервера и перезапустите его. Повторная проверка при обращении через {} с. \
                     Попытки раздач не расходуются.",
                    RECHECK.as_secs()
                ),
                None,
                Some(Level::Error),
            );
        }
        *cached = Some(Check {
            status,
            until: now + RECHECK,
        });
    }
}
