// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Anistar: category listings (anime / hentai / dorams) → post pages → `engine/gettorrent.php`.
//! Requests go to `alias` (request host) while FileDB urls stay on `host`.
//!
//! Route: `/cron/anistar/parse?limit_page`.

pub mod categories;
pub mod parser;

use crab_core::trackers::parse_status::ListingAttempt;
use std::time::Instant;

use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;

use crab_core::conf;
use crab_core::net::Req;
use crab_core::parsing::{
    parser_log,
    release::{Release, Run},
};
use crab_core::trackers::{self, ParseLock};
use crab_core::util::is_blank;

use crate::common::{b, int_param, kv, secs};
use parser::TRACKER;

static PARSE_LOCK: ParseLock = ParseLock::new();

pub async fn parse(limit_page: i32) -> String {
    parse_response(limit_page).await.1
}

async fn parse_response(limit_page: i32) -> (StatusCode, String) {
    trackers::flat::run_parse_response(TRACKER, &PARSE_LOCK, || run_parse(limit_page)).await
}

async fn run_parse(limit_page: i32) -> (StatusCode, String) {
    let sw = Instant::now();
    let config = conf();
    let settings = &config.Anistar;
    let rq_host = settings.rq_host().trim_end_matches('/').to_owned();
    let canon_host = settings.host.trim_end_matches('/');
    if is_blank(&rq_host) || is_blank(canon_host) {
        parser_log::write(TRACKER, "Config missing: host or request host");
        return (StatusCode::SERVICE_UNAVAILABLE, "config missing".into());
    }
    let cookie = settings.cookie_opt();
    parser_log::write_kv(
        TRACKER,
        "Starting parse",
        &kv!(
            "limitPage" => limit_page,
            "host" => canon_host,
            "rqHost" => rq_host,
            "cookieSet" => b(cookie.is_some())
        ),
    );
    let mut run = match Run::start(TRACKER, settings, limit_page) {
        Ok(run) => run,
        Err(paused) => return paused,
    };
    let ct = run.cancel.clone();
    let req = Req::new()
        .cp1251()
        .cookie_opt(cookie)
        .useproxy(settings.useproxy)
        .cancel(&ct);
    let list_req = req.clone().referer(format!("{rq_host}/"));
    'categories: for cat in run.sections(categories::MAP, |cat| cat.id) {
        let category = cat.id;
        let (mut page, mut last_page) = run.page_range(cat.id, limit_page);
        while page <= last_page {
            run.begin_page(cat.id, page, last_page);
            let list_url = if page == 1 {
                format!("{rq_host}/{category}/")
            } else {
                format!("{rq_host}/{category}/page/{page}/")
            };
            let attempt = ListingAttempt::new(TRACKER, Some(&ct));
            let before = run.failed;
            let html = run.read_listing(&list_url, &list_req).await;
            let Some(html) = html else {
                if run.unavailable {
                    break 'categories;
                }
                break;
            };
            if page == 1 && limit_page <= 0 {
                last_page = parser::detect_last_page(&html, Some(category));
            }
            let mut posts = parser::extract_post_urls(&html, canon_host);
            if posts.is_empty() {
                run.empty_pages += 1;
                parser_log::write(
                    TRACKER,
                    format!("No posts cat={category} page={page} bytes={}", html.len()),
                );
                break;
            }
            run.resume_posts(&mut posts, last_page);
            let detail_req = req.clone().referer(&list_url);
            for post in posts {
                let url = post.replacen(canon_host, &rq_host, 1);
                run.process_post(&url, &detail_req, |detail| {
                    parser::parse_detail_torrents(detail, &post, cat.types)
                        .into_iter()
                        .map(|t| Release {
                            row: t.t,
                            download: format!("{rq_host}{}", t.download_path),
                        })
                        .collect()
                })
                .await;
                if run.unavailable {
                    break 'categories;
                }
            }
            attempt.finish(run.failed == before);
            page += 1;
        }
    }
    run.finish(&secs(sw))
}

// ---------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParseQ {
    limit_page: Option<String>,
}

pub fn router() -> Router {
    Router::new().route("/cron/anistar/parse", get(h_parse).post(h_parse))
}

async fn h_parse(Query(q): Query<ParseQ>) -> (StatusCode, String) {
    parse_response(int_param(&q.limit_page, 0)).await
}
