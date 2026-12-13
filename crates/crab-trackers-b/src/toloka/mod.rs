// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Toloka: login-cookie flow, hourly parse, page-map rebuild, resumable ParseAll and ParseLatest.
//! Magnets are built from the downloaded .torrent.

pub mod parser;
mod session;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use crab_core::models::TaskMap;
use crab_core::parsing::{bencode, parser_log};
use crab_core::trackers::{self, flat, LatestLock, ParseAllStarter, ParseLock, WorkFlag};
use crab_core::{conf, fdb, util};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::common;
pub use session::{configured, login_checker};
use session::{Error, Session};

pub const TRACKER_NAME: &str = "toloka";
const TASK_PARSE_PATH: &str = "Data/temp/toloka_taskParse.json";
const HOURLY_CATS: [&str; 8] = ["16", "96", "19", "139", "32", "173", "174", "44"];

const UPDATE_CATS: [&str; 22] = [
    // Українське озвучення
    "16", "32", "19", "44", "127", // Українське кіно
    "84", "42", "124", "125", // HD українською
    "96", "173", "139", "174", "140",
    // Документальні фільми українською
    "12", "131", "230", "226", "227", "228", "229",
    // Телевізійні шоу та програми
    "132",
];

static TASK_PARSE: Lazy<Mutex<TaskMap>> =
    Lazy::new(|| Mutex::new(common::load_task_map(TASK_PARSE_PATH)));
static PARSE_LOCK: ParseLock = ParseLock::new();
static PARSE_ALL_TASK_WORK: WorkFlag = WorkFlag::new();
static UPDATE_TASKS_WORK: WorkFlag = WorkFlag::new();
static PARSE_LATEST_LOCK: LatestLock = LatestLock::new();

pub struct Starter;

#[async_trait]
impl ParseAllStarter for Starter {
    fn tracker_name(&self) -> &'static str {
        TRACKER_NAME
    }
    async fn parse_all_task(&self) -> String {
        h_parse_all_task().await.1
    }
}

async fn listing(session: &Session, path: &str, ct: &CancellationToken) -> Result<String, Error> {
    let html = String::from_utf8(session.read(path, ct).await?)
        .map_err(|_| Error::Page("invalid listing encoding"))?;
    if !parser::looks_like_forum_listing(&html) {
        return Err(Error::Page("unrecognized forum listing"));
    }
    Ok(html)
}

async fn first_page(
    session: &Session,
    cat: &str,
    ct: &CancellationToken,
) -> Result<(String, Option<parser::Pager>), Error> {
    let html = listing(session, &format!("f{cat}?sort=8"), ct).await?;
    let pager = parser::first_page_pager(&html, Some(cat));
    let mut pagers = session.pagers.lock();
    if let Some(pager) = pager {
        pagers.insert(cat.to_owned(), pager);
    } else {
        pagers.remove(cat);
    }
    Ok((html, pager))
}

async fn page_html(
    session: &Session,
    cat: &str,
    page: i32,
    ct: &CancellationToken,
) -> Result<Option<String>, Error> {
    if parser::get_types_for_category(cat).is_none() || page < 0 {
        return Err(Error::Page("invalid category or page"));
    }
    if page == 0 {
        return Ok(Some(first_page(session, cat, ct).await?.0));
    }
    let cached = session.pagers.lock().get(cat).copied();
    let pager = match cached {
        Some(pager) => pager,
        None => first_page(session, cat, ct)
            .await?
            .1
            .ok_or(Error::Page("unrecognized pagination"))?,
    };
    if page >= pager.pages {
        return Ok(None);
    }
    let offset = i64::from(page) * pager.step;
    Ok(Some(
        listing(session, &format!("f{cat}-{offset}?sort=8"), ct).await?,
    ))
}

async fn process(
    session: &Session,
    cat: &str,
    page: i32,
    ct: &CancellationToken,
) -> Result<bool, Error> {
    let Some(html) = page_html(session, cat, page, ct).await? else {
        return Ok(true);
    };
    let list = parser::parse_listing(&html, cat);
    let expected = list.torrents.len() + list.unreadable;
    let stop = &OnceLock::new();
    let saved = fdb::upsert_counted(list.torrents, fdb::by_url, |mut row, cached| async move {
        if stop.get().is_some() || ct.is_cancelled() {
            return None;
        }
        if let Some(previous) = cached.filter(|c| {
            c.title == row.t.title
                && c.sizeName == row.t.sizeName
                && util::magnet_infohash(&c.magnet).is_some()
        }) {
            row.t.magnet = previous.magnet;
        } else {
            let path = format!("download.php?id={}", row.download_id);
            match session.read(&path, ct).await {
                Ok(bytes) => row.t.magnet = bencode::magnet(&bytes)?,
                Err(e) => {
                    if !e.page_failure() {
                        let _ = stop.set(e);
                    }
                    return None;
                }
            }
        }
        Some(row)
    })
    .await;
    trackers::check(ct)?;
    if let Some(error) = stop.get() {
        return Err(error.clone());
    }
    if saved < expected {
        parser_log::write(TRACKER_NAME, format!("Category {cat}, page {page}: {saved}/{expected} torrents saved, {} unreadable rows", list.unreadable));
    }
    Ok(saved == expected)
}

async fn parse_page(cat: String, page: i32, ct: CancellationToken) -> Result<bool, Error> {
    let session = session::get(false, &ct).await?;
    let result = process(&session, &cat, page, &ct).await;
    match result {
        Ok(done) => {
            trackers::parse_status::record(TRACKER_NAME, done);
            Ok(done)
        }
        Err(e) => {
            parser_log::write(TRACKER_NAME, format!("Category {cat}, page {page}: {e}"));
            match &e {
                Error::Auth(_) => session::invalidate(&session, &e).await,
                Error::Cancelled(_) => (),
                _ => trackers::parse_status::record(TRACKER_NAME, false),
            }
            if e.page_failure() {
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}

async fn parse_response(page: i32) -> (StatusCode, String) {
    if page < 0 {
        return (StatusCode::BAD_REQUEST, "page must be non-negative".into());
    }
    flat::parse_categories(TRACKER_NAME, &PARSE_LOCK, page, HOURLY_CATS, "", parse_page).await
}

pub async fn parse(page: i32) -> String {
    parse_response(page).await.1
}

fn unavailable(error: Error) -> (StatusCode, String) {
    parser_log::write(TRACKER_NAME, error.to_string());
    (StatusCode::SERVICE_UNAVAILABLE, error.to_string())
}

async fn update_map(session: Arc<Session>, ct: CancellationToken) -> anyhow::Result<()> {
    let mut failed = 0;
    for cat in UPDATE_CATS {
        trackers::check(&ct)?;
        let result = first_page(&session, cat, &ct).await;
        let pager = match result {
            Ok((_, Some(pager))) => pager,
            Ok((_, None)) => {
                parser_log::write(
                    TRACKER_NAME,
                    format!("UpdateTasksParse cat={cat}: unrecognized pagination"),
                );
                failed += 1;
                continue;
            }
            Err(e) => {
                parser_log::write(TRACKER_NAME, format!("UpdateTasksParse cat={cat}: {e}"));
                if e.page_failure() {
                    failed += 1;
                    continue;
                }
                if matches!(e, Error::Auth(_)) {
                    session::invalidate(&session, &e).await;
                }
                return Err(e.into());
            }
        };
        let mut map = TASK_PARSE.lock();
        let slots = map.entry(cat.to_owned()).or_default();
        common::ensure_pages(slots, pager.pages);
        let pruned = parser::prune_pages_beyond_page_count(Some(slots), pager.pages);
        if pruned > 0 {
            parser_log::write(
                TRACKER_NAME,
                format!(
                    "UpdateTasksParse cat={cat}: {} pages, {pruned} old slots removed",
                    pager.pages
                ),
            );
        }
        trackers::cycle::write_json_atomic(TASK_PARSE_PATH, &*map)?;
    }
    anyhow::ensure!(failed == 0, "{failed} forum maps could not be read");
    Ok(())
}

async fn h_update_tasks_parse() -> (StatusCode, String) {
    if trackers::is_tracker_disabled(TRACKER_NAME) {
        return (StatusCode::OK, trackers::DISABLED_RESULT.into());
    }
    let session = match session::get(false, &trackers::app_stopping()).await {
        Ok(session) => session,
        Err(error) => return unavailable(error),
    };
    let body = trackers::run_update_tasks_parse_in_background(
        TRACKER_NAME,
        &UPDATE_TASKS_WORK,
        move |ct| update_map(session, ct),
    );
    (StatusCode::OK, body)
}

pub async fn update_tasks_parse() -> String {
    h_update_tasks_parse().await.1
}

pub fn parse_all_task() -> String {
    trackers::run_parse_all_task_in_background(
        TRACKER_NAME,
        &PARSE_ALL_TASK_WORK,
        |ct| async move {
            session::get(false, &ct).await?;
            flat::flat_parse_all(
                TRACKER_NAME,
                &TASK_PARSE,
                TASK_PARSE_PATH,
                &PARSE_LOCK,
                || conf().Toloka.parse_delay(),
                ct,
                parse_page,
            )
            .await
        },
    )
}

async fn h_parse_all_task() -> (StatusCode, String) {
    if trackers::is_tracker_disabled(TRACKER_NAME) {
        return (StatusCode::OK, trackers::DISABLED_RESULT.into());
    }
    match session::get(false, &trackers::app_stopping()).await {
        Ok(_) => (StatusCode::OK, parse_all_task()),
        Err(error) => unavailable(error),
    }
}

async fn latest_response(pages: i32) -> (StatusCode, String) {
    flat::run_latest_response(TRACKER_NAME, &PARSE_LATEST_LOCK, || async {
        if pages > 0 {
            if let Err(error) = session::get(false, &trackers::app_stopping()).await {
                return unavailable(error);
            }
        }
        flat::flat_parse_latest_response(
            TRACKER_NAME,
            &TASK_PARSE,
            TASK_PARSE_PATH,
            &PARSE_LOCK,
            || conf().Toloka.parse_delay(),
            pages,
            parse_page,
        )
        .await
    })
    .await
}

pub async fn parse_latest(pages: i32) -> String {
    latest_response(pages).await.1
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PageQ {
    page: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LatestQ {
    pages: Option<String>,
}

async fn h_parse(Query(q): Query<PageQ>) -> (StatusCode, String) {
    parse_response(common::q_int(&q.page, 0)).await
}

async fn h_parse_latest(Query(q): Query<LatestQ>) -> (StatusCode, String) {
    latest_response(common::q_int(&q.pages, 5)).await
}

pub fn router() -> Router {
    Router::new()
        .route("/cron/toloka/parse", get(h_parse).post(h_parse))
        .route(
            "/cron/toloka/updatetasksparse",
            get(h_update_tasks_parse).post(h_update_tasks_parse),
        )
        .route(
            "/cron/toloka/parsealltask",
            get(h_parse_all_task).post(h_parse_all_task),
        )
        .route(
            "/cron/toloka/parselatest",
            get(h_parse_latest).post(h_parse_latest),
        )
}
