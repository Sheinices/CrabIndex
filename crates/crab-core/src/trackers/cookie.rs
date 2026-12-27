// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! A cached login belongs to the request address that issued it. Use the
//! address captured for the request, even if the config changed while waiting.

use parking_lot::Mutex;
use std::time::{Duration, Instant};

struct Session {
    site: String,
    cookie: String,
    created: Instant,
}

pub struct CookieCache {
    session: Mutex<Option<Session>>,
    ttl: Duration,
}

impl CookieCache {
    pub const fn new(ttl: Duration) -> Self {
        Self {
            session: Mutex::new(None),
            ttl,
        }
    }

    pub fn get(&self, site: &str) -> Option<String> {
        let mut session = self.session.lock();
        let cached = session.as_ref()?;
        if cached.created.elapsed() >= self.ttl {
            *session = None;
            return None;
        }
        (cached.site == site.trim_end_matches('/')).then(|| cached.cookie.clone())
    }

    pub fn set(&self, site: &str, cookie: String) {
        *self.session.lock() = Some(Session {
            site: site.trim_end_matches('/').to_owned(),
            cookie,
            created: Instant::now(),
        });
    }

    pub fn remove(&self, site: &str) {
        let mut session = self.session.lock();
        if session
            .as_ref()
            .is_some_and(|s| s.site == site.trim_end_matches('/'))
        {
            *session = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_issuing_site_can_read_or_invalidate_its_cookie() {
        let cache = CookieCache::new(Duration::from_secs(60));
        let first = "https://site.test";
        let second = "https://other.test";
        cache.set(first, "session=first".into());
        for site in [
            second,
            "http://site.test",
            "https://site.test:8443",
            "https://site.test/mirror",
        ] {
            assert!(cache.get(site).is_none());
            cache.remove(site);
        }
        assert_eq!(
            cache.get("https://site.test/").as_deref(),
            Some("session=first")
        );

        cache.set(second, "session=second".into());
        cache.remove(first);
        assert!(cache.get(first).is_none());
        assert_eq!(cache.get(second).as_deref(), Some("session=second"));
        cache.remove(second);
        assert!(cache.get(second).is_none());
    }

    #[test]
    fn expired_cookie_is_discarded() {
        let cache = CookieCache::new(Duration::ZERO);
        cache.set("https://site.test", "test".into());
        assert!(cache.get("https://site.test").is_none());
    }
}
