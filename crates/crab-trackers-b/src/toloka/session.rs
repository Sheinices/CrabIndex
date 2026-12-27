// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crab_core::config::{AppOptions, TrackerSettings};
use crab_core::net::http::read_body;
use crab_core::trackers::{self, login_status, Cancelled};
use crab_core::{conf, rx};
use once_cell::sync::Lazy;
use reqwest::{cookie::Jar, redirect::Policy, Client, StatusCode, Url};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{parser, TRACKER_NAME};

#[derive(Clone, Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("{0}")]
    Auth(&'static str),
    #[error("upstream HTTP {0}")]
    Http(StatusCode),
    #[error("{0}")]
    Source(&'static str),
    #[error("{0}")]
    Page(&'static str),
    #[error(transparent)]
    Cancelled(#[from] Cancelled),
}

impl Error {
    pub fn page_failure(&self) -> bool {
        matches!(
            self,
            Self::Page(_) | Self::Http(StatusCode::NOT_FOUND | StatusCode::GONE)
        )
    }
}

fn has_password(settings: &TrackerSettings) -> bool {
    !settings.login_u().trim().is_empty() && !settings.login_p().trim().is_empty()
}

pub fn configured(settings: &TrackerSettings) -> bool {
    settings.cookie_opt().is_some() || has_password(settings)
}

pub(super) struct Session {
    client: Client,
    base: Url,
    pub pagers: parking_lot::Mutex<HashMap<String, parser::Pager>>,
}

impl Session {
    async fn login(settings: &TrackerSettings) -> Result<Arc<Self>, Error> {
        if !configured(settings) {
            return Err(Error::Auth(
                "Toloka requires a login and password or a session cookie",
            ));
        }
        if let Some(cookie) = settings.cookie_opt() {
            match Self::authenticate(settings, Some(cookie)).await {
                Err(Error::Auth(_)) if has_password(settings) => {}
                result => return result,
            }
        }
        Self::authenticate(settings, None).await
    }

    async fn authenticate(
        settings: &TrackerSettings,
        cookie: Option<&str>,
    ) -> Result<Arc<Self>, Error> {
        let base = Url::parse(&format!("{}/", settings.host.trim_end_matches('/')))
            .map_err(|_| Error::Source("invalid Toloka host"))?;
        let jar = Arc::new(Jar::default());
        if let Some(cookie) = cookie {
            for pair in cookie.split(';').map(str::trim).filter(|s| s.contains('=')) {
                jar.add_cookie_str(&format!("{pair}; Path=/"), &base);
            }
        }
        let origin = base.origin();
        let client = Client::builder()
            .cookie_provider(jar)
            .user_agent(concat!("CrabIndex/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .redirect(Policy::custom(move |attempt| {
                if attempt.url().origin() == origin && attempt.previous().len() < 5 {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .map_err(|_| Error::Source("unable to initialize HTTP client"))?;
        let session = Arc::new(Self {
            client,
            base,
            pagers: Default::default(),
        });
        if cookie.is_none() {
            let form = [
                ("username", settings.login_u()),
                ("password", settings.login_p()),
                ("autologin", "on"),
                ("ssl", "on"),
                ("redirect", "index.php?"),
                ("login", "Вхід"),
            ];
            let response = session
                .client
                .post(session.url("login.php")?)
                .form(&form)
                .send()
                .await
                .map_err(|_| Error::Source("login request failed"))?;
            check_status(response.status())?;
        }
        let html = session.fetch("").await?;
        let home =
            std::str::from_utf8(&html).map_err(|_| Error::Source("invalid login response"))?;
        if !rx::is_match_i(
            home,
            r#"href\s*=\s*["'][^"']*login\.php\?logout=true(?:&|["'])"#,
        ) {
            return Err(Error::Auth("Toloka did not confirm the session"));
        }
        Ok(session)
    }

    fn url(&self, path: &str) -> Result<Url, Error> {
        let url = self
            .base
            .join(path)
            .map_err(|_| Error::Source("invalid Toloka URL"))?;
        if url.origin() != self.base.origin() {
            return Err(Error::Source("unexpected Toloka origin"));
        }
        Ok(url)
    }

    async fn fetch(&self, path: &str) -> Result<Vec<u8>, Error> {
        let response = self
            .client
            .get(self.url(path)?)
            .header(reqwest::header::REFERER, self.base.as_str())
            .send()
            .await
            .map_err(|_| Error::Source("request to Toloka failed"))?;
        check_status(response.status())?;
        if response.url().path().ends_with("/login.php") {
            return Err(Error::Auth("Toloka requested sign-in"));
        }
        let bytes = read_body(response, 0)
            .await
            .ok_or(Error::Source("incomplete or oversized response"))?;
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<')
            && std::str::from_utf8(&bytes).is_ok_and(parser::is_login_form)
        {
            return Err(Error::Auth("Toloka requested sign-in"));
        }
        Ok(bytes)
    }

    pub async fn read(&self, path: &str, ct: &CancellationToken) -> Result<Vec<u8>, Error> {
        tokio::select! {
            biased;
            _ = ct.cancelled() => Err(Cancelled.into()),
            result = self.fetch(path) => result,
        }
    }
}

fn check_status(status: StatusCode) -> Result<(), Error> {
    match status {
        StatusCode::OK => Ok(()),
        StatusCode::UNAUTHORIZED => Err(Error::Auth("Toloka rejected the session")),
        _ => Err(Error::Http(status)),
    }
}

struct Cached {
    config: Weak<AppOptions>,
    until: Instant,
    result: Result<Arc<Session>, Error>,
}

const RETRY: Duration = Duration::from_secs(5 * 60);
static CACHE: Lazy<Mutex<Option<Cached>>> = Lazy::new(|| Mutex::new(None));

pub(super) async fn get(force: bool, ct: &CancellationToken) -> Result<Arc<Session>, Error> {
    let run = async {
        let mut cache = CACHE.lock().await;
        let options = conf();
        let config = Arc::downgrade(&options);
        if let Some(c) = cache.as_ref() {
            if !force && c.config.ptr_eq(&config) && c.until > Instant::now() {
                return c.result.clone();
            }
        }
        let result = Session::login(&options.Toloka).await;
        login_status::report_for(
            TRACKER_NAME,
            &options,
            result.as_ref().map(|_| ()).map_err(ToString::to_string),
        );
        let ttl = if result.is_ok() {
            Duration::from_secs(3600)
        } else {
            RETRY
        };
        *cache = Some(Cached {
            config,
            until: Instant::now() + ttl,
            result: result.clone(),
        });
        result
    };
    tokio::select! {
        biased;
        _ = ct.cancelled() => Err(Cancelled.into()),
        result = run => result,
    }
}

/// An old in-flight request must not invalidate a newer login.
pub(super) async fn invalidate(session: &Arc<Session>, error: &Error) {
    let mut cache = CACHE.lock().await;
    if let Some(c) = cache.as_mut() {
        if c.result.as_ref().is_ok_and(|s| Arc::ptr_eq(s, session)) {
            if let Some(options) = c.config.upgrade() {
                login_status::report_for(TRACKER_NAME, &options, Err(error.to_string()));
            }
            c.result = Err(error.clone());
            c.until = Instant::now() + RETRY;
        }
    }
}

pub fn login_checker() -> login_status::Checker {
    Arc::new(|| {
        Box::pin(async {
            get(true, &trackers::app_stopping())
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    })
}
