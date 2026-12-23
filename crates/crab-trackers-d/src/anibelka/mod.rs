// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! anibelka sync - anonymous only. Never logs in: passkeys must not enter magnets.
//!
//! Routes: `/cron/anibelka/{parse,updatetasksparse,parsealltask,parselatest}`.

pub mod categories;
pub mod parser;

mod source;

pub use source::last_refusal;

use async_trait::async_trait;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Deserialize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crab_core::models::TaskMap;
use crab_core::parsing::{bencode, parser_log};
use crab_core::trackers::{
    self, cycle, flat, parse_status, LatestLock, ParseAllStarter, ParseLock, WorkFlag,
};
use crab_core::{conf, fdb, util};

use crate::common::{self, cached_row, q_int, same_trimmed, Counts};
use parser::TRACKER_NAME as TRACKER;

const TASK_PARSE_PATH: &str = "Data/temp/anibelka_taskParse.json";
const CURSOR_PATH: &str = "Data/temp/anibelka_parseCursor.json";
// Let the handler return before the 900 s cron timeout.
const FRESH_BUDGET: Duration = Duration::from_secs(14 * 60);

static TASK_PARSE: Lazy<Mutex<TaskMap>> =
    Lazy::new(|| Mutex::new(common::load_task_map(TASK_PARSE_PATH)));

static PARSE_LOCK: ParseLock = ParseLock::new();
static PARSE_ALL_TASK_WORK: WorkFlag = WorkFlag::new();
static UPDATE_TASKS_WORK: WorkFlag = WorkFlag::new();
static PARSE_LATEST_LOCK: LatestLock = LatestLock::new();

fn host() -> anyhow::Result<String> {
    let host = common::trim_host(&conf().Anibelka.rq_host());
    anyhow::ensure!(!util::is_blank(&host), "config missing");
    Ok(host)
}

fn parse_delay() -> i32 {
    conf().Anibelka.parse_delay()
}

pub async fn parse(page: i32) -> String {
    parse_response(page).await.1
}

async fn parse_response(page: i32) -> (StatusCode, String) {
    let cursor = cycle::ForumCursor::new(CURSOR_PATH, &[conf().Anibelka.rq_host()]);
    flat::parse_categories_with_cursor(
        TRACKER,
        &PARSE_LOCK,
        page,
        categories::ids(),
        "",
        Some((cursor, FRESH_BUDGET)),
        parse_page,
    )
    .await
}

pub fn update_tasks_parse() -> String {
    trackers::run_update_tasks_parse_in_background(&Starter, &UPDATE_TASKS_WORK, |ct| async move {
        rebuild_tasks(&ct).await
    })
}

pub fn parse_all_task() -> String {
    trackers::run_parse_all_task_in_background(&Starter, &PARSE_ALL_TASK_WORK, |ct| async move {
        if TASK_PARSE.lock().is_empty() {
            rebuild_tasks(&ct).await?;
        }
        flat::flat_parse_all(
            TRACKER,
            &TASK_PARSE,
            TASK_PARSE_PATH,
            &PARSE_LOCK,
            parse_delay,
            ct,
            parse_page,
        )
        .await
    })
}

pub async fn parse_latest(pages: i32) -> String {
    latest_response(pages).await.1
}

async fn latest_response(pages: i32) -> (StatusCode, String) {
    flat::run_latest_response(&Starter, &PARSE_LATEST_LOCK, || async {
        if TASK_PARSE.lock().is_empty() {
            if let Err(error) = rebuild_tasks(&trackers::app_stopping()).await {
                parser_log::write(TRACKER, format!("ParseLatest: {error}"));
                return (StatusCode::SERVICE_UNAVAILABLE, error.to_string());
            }
        }
        flat::flat_parse_latest_response(
            TRACKER,
            &TASK_PARSE,
            TASK_PARSE_PATH,
            &PARSE_LOCK,
            parse_delay,
            if pages <= 0 { 5 } else { pages },
            parse_page,
        )
        .await
    })
    .await
}

// Never prune the saved queue from an incomplete refresh or an HTML error page.
async fn rebuild_tasks(ct: &CancellationToken) -> anyhow::Result<()> {
    let host = host()?;
    let mut next = TASK_PARSE.lock().clone();
    for cat in categories::ids() {
        trackers::wait_while_hourly_parse_busy(&PARSE_LOCK, ct, TRACKER).await?;
        let url = parser::forum_url(&host, cat, 0);
        let (html, _) = listing(&url, cat, ct)
            .await?
            .ok_or_else(|| anyhow::anyhow!("invalid listing f={cat}"))?;
        let last = parser::last_page_from_html(&html);
        common::merge_forum_pages(&mut next, cat, last);
    }
    trackers::check(ct)?;
    cycle::write_json_atomic(TASK_PARSE_PATH, &next)?;
    *TASK_PARSE.lock() = next;
    Ok(())
}

async fn listing(
    url: &str,
    section: &str,
    ct: &CancellationToken,
) -> anyhow::Result<Option<(String, Vec<parser::AnibelkaListingItem>)>> {
    let result = source::get(url, None, ct)
        .await?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|html| {
            let items = parser::listing_for_section(&html, section)?;
            Some((html, items))
        });
    if result.is_some() {
        source::confirm_listing(url);
    }
    parse_status::record(TRACKER, result.is_some());
    Ok(result)
}

async fn parse_page(cat: String, page: i32, ct: CancellationToken) -> anyhow::Result<bool> {
    let host = host()?;
    let url = parser::forum_url(&host, &cat, page);
    let Some((_, items)) = listing(&url, &cat, &ct).await? else {
        parser_log::write(TRACKER, format!("Invalid listing f={cat} page={page}"));
        return Ok(false);
    };

    let mut counts = Counts::default();
    for item in items {
        let topic = parser::topic_url(&host, &item.topic_id);
        let bytes = source::get(&topic, Some(&url), &ct).await?;
        let info = bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(parser::try_parse_topic_html);
        let Some(info) = info else {
            counts.failed += 1;
            parser_log::write(TRACKER, format!("Unreadable topic {}", item.topic_id));
            continue;
        };
        save_topic(&host, &item, &info, &mut counts, &ct).await?;
    }
    parser_log::write(
        TRACKER,
        format!(
            "Section f={cat} page={page} added={} updated={} skipped={} failed={}",
            counts.added, counts.updated, counts.skipped, counts.failed,
        ),
    );
    Ok(counts.failed == 0)
}

// Save each completed topic before requesting the next one. A later source pause
// leaves the page pending and the successful downloads reusable on the next run.
async fn save_topic(
    host: &str,
    item: &parser::AnibelkaListingItem,
    info: &parser::AnibelkaTopicInfo,
    counts: &mut Counts,
    ct: &CancellationToken,
) -> anyhow::Result<()> {
    let (name, original, _) = parser::parse_title(&item.title);
    if util::is_blank(&name) {
        parser_log::write(
            TRACKER,
            format!("Missing title for topic {}", item.topic_id),
        );
        counts.failed += 1;
        return Ok(());
    }
    let key = fdb::key_db(&name, &original);
    let topic = parser::topic_url(host, &item.topic_id);
    let cached = {
        let shard = fdb::open_write(&key).ok_or_else(|| anyhow::anyhow!("FileDB unavailable"))?;
        cached_row(&shard, &topic)
    };
    if let Some(row) = &cached {
        if same_trimmed(&row.title, &item.title)
            && (info.size_name.is_empty() || same_trimmed(&row.sizeName, &info.size_name))
            && util::magnet_infohash(&row.magnet).is_some()
        {
            parser_log::write_skipped(TRACKER, row, Some("no changes"));
            counts.skipped += 1;
            return Ok(());
        }
    }

    let url = parser::torrent_download_url(host, &info.torrent_id);
    let file = source::get(&url, Some(host), ct).await?.unwrap_or_default();
    let Some(mut row) =
        bencode::magnet(&file).and_then(|magnet| parser::build_torrent(host, item, info, &magnet))
    else {
        parser_log::write(
            TRACKER,
            format!("Invalid attachment for topic {}", item.topic_id),
        );
        counts.failed += 1;
        return Ok(());
    };
    if row.t.sizeName.is_empty() {
        row.t.sizeName = bencode::size_name(&file).unwrap_or_default();
    }
    trackers::check(ct)?;
    let saved = fdb::upsert_partial_with(
        row.t,
        |_, _| {},
        |t| {
            if cached.is_some() {
                parser_log::write_updated(TRACKER, t, Some("magnet/title updated"));
                counts.updated += 1;
            } else {
                parser_log::write_added(TRACKER, t);
                counts.added += 1;
            }
        },
    );
    anyhow::ensure!(
        saved.is_some(),
        "FileDB write failed for topic {}",
        item.topic_id
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// ParseAll starter + routes
// ---------------------------------------------------------------------------

pub struct Starter;

#[async_trait]
impl ParseAllStarter for Starter {
    fn tracker_name(&self) -> &'static str {
        TRACKER
    }

    fn archive_retry_at(&self) -> Option<DateTime<Utc>> {
        let host = conf().Anibelka.rq_host();
        let refused = last_refusal(&host).map(|pause| pause.until);
        refused.max(crab_core::net::cf::retry_at(&host))
    }

    async fn parse_all_task(&self) -> String {
        parse_all_task()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PageQ {
    page: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PagesQ {
    pages: Option<String>,
}

async fn parse_h(Query(q): Query<PageQ>) -> (StatusCode, String) {
    parse_response(q_int(&q.page, 0)).await
}

async fn update_tasks_parse_h() -> String {
    update_tasks_parse()
}

async fn parse_all_task_h() -> String {
    parse_all_task()
}

async fn parse_latest_h(Query(q): Query<PagesQ>) -> (StatusCode, String) {
    latest_response(q_int(&q.pages, 5)).await
}

pub fn router() -> Router {
    Router::new()
        .route("/cron/anibelka/parse", get(parse_h).post(parse_h))
        .route(
            "/cron/anibelka/updatetasksparse",
            get(update_tasks_parse_h).post(update_tasks_parse_h),
        )
        .route(
            "/cron/anibelka/parsealltask",
            get(parse_all_task_h).post(parse_all_task_h),
        )
        .route(
            "/cron/anibelka/parselatest",
            get(parse_latest_h).post(parse_latest_h),
        )
}
