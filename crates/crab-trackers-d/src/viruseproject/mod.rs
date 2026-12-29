// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! viruseproject sync - category listings → release pages → one row per quality (.torrent → magnet).
//!
//! Route: `GET /cron/viruseproject/parse?limit_page=N` (N ≤ 0 → detect from pagination-end).

pub mod categories;
pub mod parser;

use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use std::time::Instant;

use crab_core::conf;
use crab_core::net::Req;
use crab_core::parsing::{
    parser_log,
    release::{Release, Run},
};
use crab_core::trackers::{self, parse_status::ListingAttempt, ParseLock};

use crate::common::{self, q_int, secs_f1};
use parser::TRACKER_NAME as TRACKER;

static PARSE_LOCK: ParseLock = ParseLock::new();

pub async fn parse(limit_page: i32) -> String {
    parse_response(limit_page).await.1
}

async fn parse_response(limit_page: i32) -> (StatusCode, String) {
    trackers::flat::run_parse_response(TRACKER, &PARSE_LOCK, || run_parse(limit_page)).await
}

async fn run_parse(limit_page: i32) -> (StatusCode, String) {
    let config = conf();
    let settings = &config.Viruseproject;
    let host = common::trim_host(&settings.rq_host());
    let canonical = common::trim_host(&settings.host);
    if host.is_empty() || canonical.is_empty() {
        parser_log::write(TRACKER, "Config missing - add Viruseproject.host");
        return (StatusCode::SERVICE_UNAVAILABLE, "config missing".into());
    }

    let sw = Instant::now();
    let mut run = match Run::start(TRACKER, settings, limit_page) {
        Ok(run) => run,
        Err(paused) => return paused,
    };
    let ct = run.cancel.clone();
    let req = Req::new()
        .encoding(encoding_rs::UTF_8)
        .cookie_opt(settings.cookie_opt())
        .useproxy(settings.useproxy)
        .cancel(&ct);
    parser_log::write(
        TRACKER,
        format!("Starting parse limitPage={limit_page} host={host}"),
    );
    'categories: for cat in run.sections(categories::MAP, |cat| cat.slug) {
        let step = parser::get_page_step(cat.slug);
        let (mut page, mut last_page) = run.page_range(cat.slug, limit_page);
        while page <= last_page {
            run.begin_page(cat.slug, page, last_page);
            let attempt = ListingAttempt::new(TRACKER, Some(&ct));
            let before = run.failed;
            let list_url = format!("{host}/releases/{}?start={}", cat.slug, (page - 1) * step);
            let list_req = req.clone().referer(format!("{host}/"));
            let Some(html) = run.read_listing(&list_url, &list_req).await else {
                if run.unavailable {
                    break 'categories;
                }
                break;
            };
            if page == 1 {
                last_page = parser::detect_last_page(&html, step);
                if limit_page > 0 {
                    last_page = last_page.min(limit_page);
                }
            }
            let mut posts = parser::extract_post_urls(&html, &host);
            if posts.is_empty() {
                run.empty_pages += 1;
                parser_log::write(
                    TRACKER,
                    format!(
                        "No posts cat={} page={page} bytes={} itemListView={}",
                        cat.slug,
                        html.len(),
                        html.contains("itemListView")
                    ),
                );
                break;
            }
            let post_count = posts.len();
            run.resume_posts(&mut posts, last_page);
            let detail_req = req.clone().referer(&list_url);
            for url in posts {
                run.process_post(&url, &detail_req, |detail| {
                    let post = url.replacen(&host, &canonical, 1);
                    parser::parse_detail_html(detail, &post, &host, cat.types)
                        .into_iter()
                        .map(|t| Release {
                            row: t.t,
                            download: t.download_uri,
                        })
                        .collect()
                })
                .await;
                if run.unavailable {
                    break 'categories;
                }
            }
            attempt.finish(run.failed == before);
            parser_log::write(
                TRACKER,
                format!(
                    "Category cat={} page={page}/{last_page} posts={post_count} failed={}",
                    cat.slug,
                    run.failed - before
                ),
            );
            page += 1;
        }
    }
    run.finish(&secs_f1(sw))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParseQ {
    limit_page: Option<String>,
}

async fn parse_h(Query(q): Query<ParseQ>) -> (StatusCode, String) {
    parse_response(q_int(&q.limit_page, 0)).await
}

pub fn router() -> Router {
    Router::new().route("/cron/viruseproject/parse", get(parse_h))
}
