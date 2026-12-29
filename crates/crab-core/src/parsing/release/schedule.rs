// SPDX-License-Identifier: AGPL-3.0-or-later

//! Leave time for the last request and FileDB flush before cron's 900 s
//! timeout. A manual full crawl has no deadline and never moves this cursor.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::time::Instant;

use crate::trackers::{self, cycle};

const BUDGET: Duration = Duration::from_secs(14 * 60);

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Position {
    source: String,
    section: String,
    page: i32,
    last_page: i32,
    completed: BTreeSet<String>,
}

pub(super) struct Schedule {
    path: String,
    resume: Option<Position>,
    current: Position,
    pub deadline: Instant,
    pub exhausted: bool,
}

impl Schedule {
    pub fn load(tracker: &str, host: &str, limit: i32) -> Option<Self> {
        if limit <= 0 {
            return None;
        }
        let path = format!("Data/temp/{tracker}-release-position.json");
        let source = cycle::compute_fingerprint(&[host.to_owned(), limit.to_string()]);
        let resume = trackers::read_json_file::<Position>(&path).filter(|p| {
            p.source == source && p.page > 0 && p.page <= p.last_page && p.last_page <= limit
        });
        Some(Self {
            path,
            resume,
            current: Position {
                source,
                ..Position::default()
            },
            deadline: Instant::now() + BUDGET,
            exhausted: false,
        })
    }

    pub fn resume_at(&self, section: &str) -> Option<(i32, i32)> {
        let saved = self.resume.as_ref().filter(|s| s.section == section)?;
        Some((saved.page, saved.last_page))
    }

    pub fn page(&mut self, section: &str, page: i32, last_page: i32) {
        self.current.section = section.to_owned();
        self.current.page = page;
        self.current.last_page = last_page;
        self.current.completed.clear();
    }

    pub fn posts(&mut self, posts: &mut Vec<String>, last_page: i32) {
        self.current.last_page = last_page;
        let Some(saved) = self
            .resume
            .as_ref()
            .filter(|s| s.section == self.current.section && s.page == self.current.page)
        else {
            return;
        };
        // A new post can appear ahead of the interrupted one. Skip only
        // completed posts still present on this page, even after a reorder.
        posts.retain(|url| {
            let key = post_key(url);
            if saved.completed.contains(&key) {
                self.current.completed.insert(key);
                return false;
            }
            true
        });
    }

    pub fn complete(&mut self, url: &str) {
        self.current.completed.insert(post_key(url));
    }

    pub fn finish(&self) -> std::io::Result<()> {
        if self.exhausted {
            cycle::write_json_atomic(&self.path, &self.current)?;
        } else if self.resume.is_some() {
            cycle::write_json_atomic(&self.path, &None::<Position>)?;
        }
        Ok(())
    }
}

fn post_key(url: &str) -> String {
    // AniStar stores canonical post URLs but reads from the request host.
    let path = url::Url::parse(url)
        .map(|url| url.path().to_owned())
        .unwrap_or_default();
    cycle::compute_fingerprint(&[path])
}
