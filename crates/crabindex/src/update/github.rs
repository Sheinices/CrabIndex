// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Retry safe GETs only. Every attempt starts at the release URL so an expired
//! signed redirect is never reused. The complete archive still has to pass SHA-256.

use std::time::{Duration, SystemTime};

use reqwest::{header, redirect, Client, StatusCode, Url};
use serde_json::Value;
use tokio::time::{sleep, timeout, Instant};

use super::{current_version, Asset, MAX_ARCHIVE_BYTES, REPO, STATE};

#[cfg(test)]
mod tests;

const MAX_ATTEMPTS: usize = 8;
const MAX_SMALL_FILE: usize = 1024 * 1024;

fn trusted(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            matches!(host, "github.com" | "api.github.com")
                || host.ends_with(".githubusercontent.com")
        })
}

fn client() -> Result<Client, String> {
    Client::builder()
        .user_agent(format!("CrabIndex/{}", current_version()))
        .https_only(true)
        .connect_timeout(Duration::from_secs(6))
        .read_timeout(Duration::from_secs(20))
        .referer(false)
        .redirect(redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !trusted(attempt.url()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|_| "Не удалось создать HTTP-клиент обновления".into())
}

enum Failure {
    Stop(String),
    Retry(String, Option<Duration>),
}

impl From<reqwest::Error> for Failure {
    fn from(error: reqwest::Error) -> Self {
        // Never print a GitHub download URL. It can contain a signed query string.
        let host = error.url().and_then(Url::host_str).unwrap_or("GitHub");
        let reason = if error.is_timeout() {
            "истекло время ожидания"
        } else if error.is_connect() {
            "не удалось подключиться"
        } else {
            "соединение прервано"
        };
        Self::Retry(format!("{host} — {reason}"), None)
    }
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

fn http_error(response: &reqwest::Response) -> Failure {
    let status = response.status();
    let delay = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(retry_after);
    let message = format!("GitHub вернул HTTP {}", status.as_u16());
    match status.as_u16() {
        408 | 500 | 502 | 503 | 504 => Failure::Retry(message, delay),
        // Don't hammer a throttled endpoint when it didn't specify a cooldown.
        429 => Failure::Retry(message, Some(delay.unwrap_or(Duration::from_secs(60)))),
        403 if delay.is_some() => Failure::Retry(message, delay),
        300..=399 => Failure::Stop("Отклонено перенаправление при загрузке".into()),
        _ => Failure::Stop(message),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Metadata,
    Archive,
    Checksums,
}

struct Transfer<'a> {
    kind: Kind,
    name: &'a str,
    url: &'a str,
    size: u64,
}

impl Transfer<'_> {
    fn budget(&self) -> Duration {
        // Keep metadata inside the panel's 25 s request timeout. The two file
        // budgets together leave time for verification and installation.
        Duration::from_secs(match self.kind {
            Kind::Metadata => 18,
            Kind::Archive => 240,
            Kind::Checksums => 45,
        })
    }

    async fn run(&self) -> Result<Vec<u8>, String> {
        if !Url::parse(self.url).is_ok_and(|url| trusted(&url)) {
            return Err("Недопустимый адрес загрузки обновления".into());
        }
        let budget = self.budget();
        let client = client()?;
        timeout(
            budget,
            self.fetch(&client, |bytes, message| {
                if self.kind == Kind::Metadata {
                    return;
                }
                let mut state = STATE.lock();
                if self.kind == Kind::Archive {
                    state.downloaded_bytes = bytes;
                }
                if let Some(message) = message {
                    state.message = message;
                }
            }),
        )
        .await
        .map_err(|_| {
            format!(
                "{} — истекло время загрузки ({} с)",
                self.name,
                budget.as_secs()
            )
        })?
    }

    async fn fetch(
        &self,
        client: &Client,
        progress: impl Fn(u64, Option<String>),
    ) -> Result<Vec<u8>, String> {
        let attempts = if self.kind == Kind::Metadata {
            3
        } else {
            MAX_ATTEMPTS
        };
        let deadline = Instant::now() + self.budget();
        let mut bytes = Vec::new();
        for attempt in 1..=attempts {
            if attempt > 1 {
                progress(
                    bytes.len() as u64,
                    Some(format!(
                        "Загрузка {}, попытка {attempt} из {attempts}",
                        self.name
                    )),
                );
            }
            let (reason, requested) = match self.once(client, &mut bytes, &progress).await {
                Ok(()) => return Ok(bytes),
                Err(Failure::Stop(message)) => return Err(format!("{} — {message}", self.name)),
                Err(Failure::Retry(message, delay)) => (message, delay),
            };
            if attempt == attempts {
                return Err(format!("{} — {reason} (попыток: {attempts})", self.name));
            }
            let backoff = Duration::from_secs(1 << (attempt - 1).min(2));
            let delay = requested.unwrap_or_default().max(backoff);
            if delay >= deadline.saturating_duration_since(Instant::now()) {
                return Err(format!(
                    "{} — {reason}. Повторите через {} с",
                    self.name,
                    delay.as_secs()
                ));
            }
            if self.kind != Kind::Archive || bytes.len() as u64 >= self.size {
                bytes.clear();
            }
            progress(
                bytes.len() as u64,
                Some(format!(
                    "{} — {reason}. Повтор через {} с (попытка {} из {attempts})",
                    self.name,
                    delay.as_secs(),
                    attempt + 1
                )),
            );
            sleep(delay).await;
        }
        unreachable!("at least one attempt")
    }

    async fn once(
        &self,
        client: &Client,
        bytes: &mut Vec<u8>,
        progress: &impl Fn(u64, Option<String>),
    ) -> Result<(), Failure> {
        let limit = if self.kind == Kind::Archive {
            MAX_ARCHIVE_BYTES
        } else {
            MAX_SMALL_FILE
        };
        if self.size > limit as u64 {
            return Err(Failure::Stop("файл слишком большой".into()));
        }
        let mut request = client
            .get(self.url)
            .header(header::ACCEPT_ENCODING, "identity");
        if self.kind == Kind::Metadata {
            request = request
                .header(header::ACCEPT, "application/vnd.github+json")
                .timeout(Duration::from_secs(5));
        }
        let offset = bytes.len();
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let mut response = request.send().await?;
        match response.status() {
            StatusCode::OK => {
                // A server is allowed to ignore Range and resend the entire file.
                if offset > 0 {
                    bytes.clear();
                    progress(0, None);
                }
            }
            StatusCode::PARTIAL_CONTENT if offset > 0 => {
                let expected = format!("bytes {offset}-{}/{}", self.size - 1, self.size);
                if response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|h| h.to_str().ok())
                    != Some(expected.as_str())
                {
                    bytes.clear();
                    return Err(Failure::Retry("неверная позиция докачки".into(), None));
                }
            }
            StatusCode::RANGE_NOT_SATISFIABLE if offset > 0 => {
                bytes.clear();
                return Err(Failure::Retry("сервер отклонил докачку".into(), None));
            }
            _ => return Err(http_error(&response)),
        }
        let max = if self.size == 0 {
            limit
        } else {
            self.size as usize
        };
        if response
            .content_length()
            .is_some_and(|n| n > (max - bytes.len()) as u64)
        {
            return Err(Failure::Stop("размер файла превышает ожидаемый".into()));
        }
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > max - bytes.len() {
                return Err(Failure::Stop("размер файла превышает ожидаемый".into()));
            }
            bytes.extend_from_slice(&chunk);
            progress(bytes.len() as u64, None);
        }
        if self.size > 0 && (bytes.len() as u64) < self.size {
            return Err(Failure::Retry("файл получен не полностью".into(), None));
        }
        Ok(())
    }
}

pub(super) async fn metadata() -> Result<Value, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let body = Transfer {
        kind: Kind::Metadata,
        name: "Описание релиза",
        url: &url,
        size: 0,
    }
    .run()
    .await?;
    serde_json::from_slice(&body).map_err(|_| "Неверный ответ GitHub".into())
}

pub(super) async fn download(asset: &Asset) -> Result<Vec<u8>, String> {
    let kind = if asset.name == "SHA256SUMS" {
        Kind::Checksums
    } else {
        Kind::Archive
    };
    Transfer {
        kind,
        name: &asset.name,
        url: &asset.url,
        size: asset.size,
    }
    .run()
    .await
}
