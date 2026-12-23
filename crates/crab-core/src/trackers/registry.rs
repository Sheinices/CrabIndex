// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! ParseAll starters (trackers with a resumable ParseAllTask cycle).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::sync::Arc;

#[async_trait]
pub trait ParseAllStarter: Send + Sync {
    /// Tracker slug (lowercase), e.g. "rutor".
    fn tracker_name(&self) -> &'static str;

    /// Read the listing deadline without consuming a browser probe. Trackers
    /// with their own source limits or a different request host override it.
    fn archive_retry_at(&self) -> Option<DateTime<Utc>> {
        let host = crate::conf().tracker(self.tracker_name())?.rq_host();
        crate::net::cf::retry_at(&host)
    }

    /// Kick ParseAllTask (returns ok / work / disabled / paused immediately).
    async fn parse_all_task(&self) -> String;
}

static STARTERS: Lazy<Mutex<Vec<Arc<dyn ParseAllStarter>>>> = Lazy::new(|| Mutex::new(Vec::new()));

pub fn register_parse_all_starter(s: Arc<dyn ParseAllStarter>) {
    let mut v = STARTERS.lock();
    if !v.iter().any(|x| x.tracker_name() == s.tracker_name()) {
        v.push(s);
    }
}

pub fn parse_all_starters() -> Vec<Arc<dyn ParseAllStarter>> {
    STARTERS.lock().clone()
}
