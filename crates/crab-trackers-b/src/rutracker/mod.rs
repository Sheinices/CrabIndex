// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! RuTracker Atom updates and resumable HTML archive crawling.

pub mod categories;
mod feed;
mod forum;
mod metadata;
pub mod parser;

pub use metadata::{sizes_pending, SizeBackfill};

use async_trait::async_trait;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Utc};
use crab_core::models::TaskMap;
use crab_core::net::Req;
use crab_core::parsing::parser_log;
use crab_core::trackers::parse_status;
use crab_core::trackers::{
    self, cycle, Cancelled, LatestLock, ParseAllStarter, ParseLock, WorkFlag,
};
use crab_core::{conf, time};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;

use crate::common;

pub const TRACKER_NAME: &str = "rutracker";
const TASK_PARSE_PATH: &str = "Data/temp/rutracker_taskParse.json";

fn cycle_path() -> String {
    cycle::cycle_path_for_tracker(TRACKER_NAME)
}

static TASK_PARSE: Lazy<Mutex<TaskMap>> =
    Lazy::new(|| Mutex::new(common::load_task_map(TASK_PARSE_PATH)));

static PARSE_LOCK: ParseLock = ParseLock::new();
static PARSE_ALL_TASK_WORK: WorkFlag = WorkFlag::new();
static UPDATE_TASKS_WORK: WorkFlag = WorkFlag::new();
static PARSE_LATEST_LOCK: LatestLock = LatestLock::new();

fn persist_task_parse() {
    common::persist_task_map(TASK_PARSE_PATH, &TASK_PARSE.lock());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageOutcome {
    Complete,
    Incomplete,
    TopicDeferred,
    Unavailable,
    Deferred(DateTime<Utc>),
}

impl PageOutcome {
    fn record(self) -> Self {
        if !matches!(self, Self::Deferred(_) | Self::TopicDeferred) {
            parse_status::record(TRACKER_NAME, self == Self::Complete);
        }
        self
    }
}

/// ParseAll starter registered for resume/maintenance.
pub struct Starter;

#[async_trait]
impl ParseAllStarter for Starter {
    fn tracker_name(&self) -> &'static str {
        TRACKER_NAME
    }
    async fn parse_all_task(&self) -> String {
        parse_all_task(None, 0)
    }
}

/// Hourly parse: all Atom feeds, the HTML quick list, or the explicit forum filter.
pub async fn parse(page: i32, cat: Option<String>, max_topics: i32) -> String {
    parse_response(page, cat, max_topics).await.1
}

async fn parse_response(page: i32, cat: Option<String>, max_topics: i32) -> (StatusCode, String) {
    let mut status = StatusCode::OK;
    let result_status = &mut status;
    let body = trackers::run_parse(TRACKER_NAME, &PARSE_LOCK, || async move {
        let mut log = String::new();
        let sw = Instant::now();
        let config = conf();
        let settings = &config.Rutracker;
        let feed = (page == 0).then(|| feed::base(settings)).flatten();

        let filter = cat.as_deref().filter(|c| !c.trim().is_empty());
        let mut cats: Vec<&'static str> = match filter {
            None if feed.is_some() => categories::ids(),
            None => categories::quick_parse_ids(),
            Some(c) => {
                let filter: Vec<String> = common::split_csv(c)
                    .into_iter()
                    .map(|x| x.to_lowercase())
                    .collect();
                categories::ids()
                    .into_iter()
                    .filter(|id| filter.iter().any(|f| f == id))
                    .collect()
            }
        };

        if cats.is_empty() || page < 0 {
            *result_status = StatusCode::BAD_REQUEST;
            return "unknown category or invalid page".into();
        }
        let cursor = feed
            .filter(|_| filter.is_none() && max_topics <= 0)
            .map(|base| feed::resume(base, &settings.host, &mut cats));
        let ct = trackers::app_stopping();
        let mut pages_ok = 0;
        let total = cats.len();
        let mut planned = total;
        let mut metadata = metadata::Batch::default();
        let mut unavailable = false;
        parser_log::write(
            TRACKER_NAME,
            format!(
                "Starting parse page={page}, cats={total}, maxTopics={max_topics}, source={}, first={}",
                if feed.is_some() { "Atom" } else { "HTML" },
                cats[0]
            ),
        );
        for (index, &c) in cats.iter().enumerate() {
            let result = if let Some(base) = feed {
                let read = feed::read(base, settings, c, max_topics, &ct, &mut metadata);
                let outcome = if cursor.is_some() {
                    let Ok(outcome) = timeout_at(sw + feed::HOURLY_BUDGET, read).await else {
                        planned = index;
                        let pause = format!(
                            "Atom time budget reached after {index}/{total} forums, next forum={c}"
                        );
                        parser_log::write(TRACKER_NAME, &pause);
                        log.push_str(&format!("{pause}\n"));
                        break;
                    };
                    outcome
                } else {
                    read.await
                };
                outcome.map(PageOutcome::record)
            } else {
                parse_page(c, page, &ct, max_topics, settings.topicFetchAttempts).await
            };
            match result {
                Ok(PageOutcome::Deferred(until)) => {
                    *result_status = StatusCode::SERVICE_UNAVAILABLE;
                    log.push_str(&format!("{c} - {page} - deferred until {until}\n"));
                    break;
                }
                Ok(outcome) => {
                    let complete = outcome == PageOutcome::Complete;
                    pages_ok += usize::from(complete);
                    log.push_str(&format!("{c} - {page} - {}\n", common::bool_text(complete)));
                    unavailable = outcome == PageOutcome::Unavailable;
                }
                Err(e) => {
                    log.push_str(&format!("error: {e}\n"));
                    break;
                }
            }
            // Commit before the next await. Retry a failed connection first next
            // time, but don't let a single broken feed block every later run.
            let retry_first = unavailable && index > 0;
            if let Some(cursor) = cursor.as_ref().filter(|_| !retry_first) {
                let next = cats[(index + 1) % total];
                if let Err(error) = cursor.advance(next) {
                    if *result_status != StatusCode::INTERNAL_SERVER_ERROR {
                        *result_status = StatusCode::INTERNAL_SERVER_ERROR;
                        parser_log::write(TRACKER_NAME, format!("Saving Atom cursor failed: {error}"));
                        log.push_str("error: could not save Atom cursor\n");
                    }
                }
            }
            if unavailable {
                break;
            }
        }
        if pages_ok < planned && result_status.is_success() {
            *result_status = StatusCode::BAD_GATEWAY;
        }
        if feed.is_some() {
            // A later Atom failure must not discard retries for earlier forums
            // already committed to FileDB. Avoid more requests during a pause.
            let allow_html = !unavailable && *result_status != StatusCode::SERVICE_UNAVAILABLE;
            metadata
                .refresh(settings, &ct, cursor.is_some(), allow_html)
                .await;
        }
        let state = if planned < total { "paused" } else { "finished" };
        parser_log::write(
            TRACKER_NAME,
            format!(
                "Parse {state}: {pages_ok}/{total} pages succeeded in {:.1}s",
                sw.elapsed().as_secs_f64()
            ),
        );
        log
    })
    .await;
    (status, body)
}

fn resolve_cat_filter(cat: Option<&str>) -> Option<Vec<String>> {
    let cat = cat.filter(|c| !c.trim().is_empty())?;
    let filter: Vec<String> = common::split_csv(cat)
        .into_iter()
        .map(|x| x.to_lowercase())
        .collect();
    let cats: Vec<String> = categories::ids()
        .into_iter()
        .filter(|id| filter.iter().any(|f| f == id))
        .map(|s| s.to_string())
        .collect();
    Some(cats)
}

/// Rebuild the page-slot map from live forum page counts (background).
pub fn update_tasks_parse(cat: Option<String>) -> String {
    trackers::run_update_tasks_parse_in_background(
        &Starter,
        &UPDATE_TASKS_WORK,
        move |ct| async move {
            let cat_filter = resolve_cat_filter(cat.as_deref());
            let cats: Vec<String> = cat_filter.clone().unwrap_or_else(|| {
                categories::ids()
                    .into_iter()
                    .map(|s| s.to_string())
                    .collect()
            });
            parser_log::write(
                TRACKER_NAME,
                format!("UpdateTasksParse start cats={}", cats.len()),
            );

            let mut updated = 0;
            for c in &cats {
                trackers::check(&ct)?;
                let host = conf().Rutracker.rq_host();
                let url = format!("{host}/forum/viewforum.php?f={c}");
                if let Some(until) = forum::retry_at(&host) {
                    parser_log::write(
                        TRACKER_NAME,
                        format!("UpdateTasksParse deferred until {until}"),
                    );
                    break;
                }
                trackers::throttle(TRACKER_NAME, conf().Rutracker.parse_delay(), &ct).await?;
                trackers::note_request(TRACKER_NAME);
                let Some(html) = forum::get(
                    &host,
                    &url,
                    &Req::new().useproxy(conf().Rutracker.useproxy).cancel(&ct),
                )
                .await
                else {
                    break;
                };

                let page_count = parser::effective_page_count(&html);
                if page_count < 1 {
                    continue;
                }
                updated += 1;

                let mut map = TASK_PARSE.lock();
                let val = map.entry(c.clone()).or_default();
                common::ensure_pages(val, page_count);
                let pruned = parser::prune_pages_beyond_page_count(Some(val), page_count);
                if pruned > 0 {
                    parser_log::write(TRACKER_NAME, format!("UpdateTasksParse cat={c}: pageCount={page_count}, pruned={pruned}, total={}", val.len()));
                }
            }

            if cat_filter.is_none() {
                let ids = categories::ids();
                TASK_PARSE.lock().retain(|k, _| ids.contains(&k.as_str()));
            }

            persist_task_parse();
            trackers::check(&ct)?;
            let total = cats.len();
            parser_log::write(
                TRACKER_NAME,
                format!("UpdateTasksParse refreshed {updated}/{total} forums"),
            );
            anyhow::ensure!(
                updated == total,
                "page counts unavailable for {} of {total} forums",
                total - updated
            );
            Ok(())
        },
    )
}

/// Full (or filtered) crawl of every slot in the page map (background, resumable cycle).
pub fn parse_all_task(cat: Option<String>, max_pages: i32) -> String {
    trackers::run_parse_all_task_in_background(
        &Starter,
        &PARSE_ALL_TASK_WORK,
        move |ct| async move {
            let res = parse_all_inner(cat, max_pages, &ct).await;
            persist_task_parse();
            res
        },
    )
}

struct ArchivePage {
    category: String,
    page: i32,
    order: (Option<DateTime<Utc>>, i32),
    retried: bool,
}

/// Keep short throttles in the current run. Longer pauses belong to
/// ResumeParseAll, which checks the same deadline before starting a worker.
async fn wait_for_forum(ct: &CancellationToken) -> Result<bool, Cancelled> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Some(until) = forum::retry_at(&conf().Rutracker.rq_host()) {
        let wait = (until - Utc::now()).to_std().unwrap_or_default();
        if wait > deadline.saturating_duration_since(Instant::now()) {
            return Ok(false);
        }
        trackers::sleep(wait.as_millis().max(1) as u64, ct).await?;
    }
    Ok(true)
}

async fn parse_all_inner(
    cat: Option<String>,
    max_pages: i32,
    ct: &CancellationToken,
) -> anyhow::Result<()> {
    let cat_filter = resolve_cat_filter(cat.as_deref());
    anyhow::ensure!(
        !cat_filter.as_ref().is_some_and(Vec::is_empty),
        "unknown category"
    );
    let full_run = cat_filter.is_none() && max_pages <= 0;

    let cycle_state = {
        let mut map = TASK_PARSE.lock();
        if full_run {
            let (c, count, pending) = cycle::begin_flat_full_run(TRACKER_NAME, &mut map);
            parser_log::write(
                TRACKER_NAME,
                format!(
                    "ParseAllTask start {}",
                    cycle::format_start_log(&c, pending, count)
                ),
            );
            c
        } else {
            cycle::load_flat_active_cycle(TRACKER_NAME, &mut map)
        }
    };

    let mut pending: VecDeque<ArchivePage> = {
        let map = TASK_PARSE.lock();
        let today = time::today_local();
        map.iter()
            .filter(|(k, _)| cat_filter.as_ref().map(|f| f.contains(k)).unwrap_or(true))
            .flat_map(|(k, v)| {
                v.iter()
                    .filter(|p| {
                        cycle::is_pending_in_cycle(p, &cycle_state)
                            || (!full_run && p.updateTime != today)
                    })
                    .map(|p| ArchivePage {
                        category: k.clone(),
                        page: p.page,
                        order: cycle::retry_order(p),
                        retried: false,
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    // Keep the tail of the queue across restarts without charging a host
    // pause against the page's failure budget.
    pending.make_contiguous().sort_by_key(|item| item.order);
    if max_pages > 0 && pending.len() > max_pages as usize {
        pending.truncate(max_pages as usize);
    }

    let total = pending.len() as i64;
    let mut done: i64 = 0;
    let mut failed = 0;
    let mut deferred = 0;
    trackers::report_progress(TRACKER_NAME, "ParseAllTask", 0, total, None, None);

    while let Some(mut item) = pending.pop_front() {
        trackers::check(ct)?;
        if !wait_for_forum(ct).await? {
            deferred += pending.len() + 1;
            break;
        }
        let c = &item.category;
        let page = item.page;
        trackers::yield_to_hourly_parse_and_throttle(
            &PARSE_LOCK,
            TRACKER_NAME,
            conf().Rutracker.parse_delay(),
            ct,
        )
        .await?;
        // A missing topic gets another turn through the persistent queue.
        // Consecutive retries here can exhaust the host's whole request budget.
        let outcome = parse_page(c, page, ct, 0, 1).await?;
        if let PageOutcome::Deferred(until) = outcome {
            if let Some(slot) = TASK_PARSE
                .lock()
                .get_mut(c)
                .and_then(|v| v.iter_mut().find(|p| p.page == page))
            {
                cycle::defer(slot);
            }
            persist_task_parse();
            trackers::report_progress(
                TRACKER_NAME,
                "ParseAllTask",
                done,
                total,
                Some(c),
                Some(page),
            );
            parser_log::write(
                TRACKER_NAME,
                format!("ParseAllTask paused at {c}/{page} until {until}"),
            );
            // Give the remaining pages a turn. A second pause on the same
            // page leaves it pending for ResumeParseAll, even on a one-page run.
            if item.retried {
                deferred += 1;
            } else {
                item.retried = true;
                pending.push_back(item);
            }
            continue;
        }

        let res = outcome == PageOutcome::Complete;
        if outcome == PageOutcome::TopicDeferred {
            deferred += 1;
        } else if !res {
            failed += 1;
        }
        trackers::note_request(TRACKER_NAME);
        {
            let mut map = TASK_PARSE.lock();
            if let Some(slot) = map
                .get_mut(c)
                .and_then(|v| v.iter_mut().find(|p| p.page == page))
            {
                if outcome == PageOutcome::TopicDeferred {
                    cycle::defer(slot);
                } else {
                    cycle::note_attempt(TRACKER_NAME, slot, &cycle_state, res);
                }
            }
            done += 1;
            trackers::report_progress(
                TRACKER_NAME,
                "ParseAllTask",
                done,
                total,
                Some(c),
                Some(page),
            );
            cycle::persist_after_page_if_needed(
                &cycle_path(),
                None,
                TASK_PARSE_PATH,
                &*map,
                done,
                total,
            );
        }
        if outcome == PageOutcome::Unavailable {
            break;
        }
    }

    parser_log::write(
        TRACKER_NAME,
        format!(
            "ParseAllTask attempted {done}/{total} pages, {failed} failed, {deferred} deferred"
        ),
    );
    anyhow::ensure!(failed == 0, "{failed} of {done} pages failed");
    Ok(())
}

/// First `pages` slots of every forum in the page map.
pub async fn parse_latest(pages: i32) -> String {
    parse_latest_response(pages).await.1
}

async fn parse_latest_response(pages: i32) -> (StatusCode, String) {
    let mut status = StatusCode::OK;
    let result_status = &mut status;
    let body = trackers::run_parse_latest(&Starter, &PARSE_LATEST_LOCK, || async move {
        let mut log = String::new();
        let sw = Instant::now();
        parser_log::write(TRACKER_NAME, format!("Starting ParseLatest pages={pages}"));

        let (cycle_state, work) = {
            let mut map = TASK_PARSE.lock();
            let c = cycle::load_flat_active_cycle(TRACKER_NAME, &mut map);
            let work: Vec<(String, Vec<i32>)> = map
                .iter()
                .map(|(k, v)| {
                    let mut ps: Vec<i32> = v.iter().map(|p| p.page).collect();
                    ps.sort();
                    ps.truncate(pages.max(0) as usize);
                    (k.clone(), ps)
                })
                .collect();
            (c, work)
        };

        let ct = trackers::app_stopping();
        let mut failed = 0;
        'outer: for (c, ps) in work {
            for page in ps {
                match latest_step(&c, page, &ct, &cycle_state).await {
                    Ok(PageOutcome::Complete) => log.push_str(&format!("{c} - {page}\n")),
                    Ok(PageOutcome::Deferred(until)) => {
                        *result_status = StatusCode::SERVICE_UNAVAILABLE;
                        log.push_str(&format!("{c} - {page} - deferred until {until}\n"));
                        break 'outer;
                    }
                    Ok(outcome) => {
                        failed += 1;
                        log.push_str(&format!("{c} - {page} - False\n"));
                        if outcome == PageOutcome::Unavailable {
                            break 'outer;
                        }
                    }
                    Err(e) => {
                        failed += 1;
                        log.push_str(&format!("error: {e}\n"));
                        break 'outer;
                    }
                }
            }
        }

        persist_task_parse();
        if failed > 0 && result_status.is_success() {
            *result_status = StatusCode::BAD_GATEWAY;
        }
        parser_log::write(
            TRACKER_NAME,
            format!(
                "ParseLatest finished with {failed} failed pages in {:.1}s",
                sw.elapsed().as_secs_f64()
            ),
        );
        log
    })
    .await;
    if body == trackers::PAUSED_RESULT {
        status = StatusCode::SERVICE_UNAVAILABLE;
    }
    (status, body)
}

async fn latest_step(
    c: &str,
    page: i32,
    ct: &CancellationToken,
    cy: &cycle::ParseAllCycleState,
) -> Result<PageOutcome, Cancelled> {
    trackers::yield_to_hourly_parse_and_throttle(
        &PARSE_LOCK,
        TRACKER_NAME,
        conf().Rutracker.parse_delay(),
        ct,
    )
    .await?;
    let res = parse_page(c, page, ct, 0, conf().Rutracker.topicFetchAttempts).await?;
    if !matches!(res, PageOutcome::Deferred(_)) {
        trackers::note_request(TRACKER_NAME);
    }
    if res == PageOutcome::Complete {
        let mut map = TASK_PARSE.lock();
        if let Some(slot) = map
            .get_mut(c)
            .and_then(|v| v.iter_mut().find(|p| p.page == page))
        {
            cycle::mark_done_in_cycle(slot, cy);
        }
    }
    Ok(res)
}

/// Process one forum listing and its topics. Failed reads remain eligible for retry.
async fn parse_page(
    cat: &str,
    page: i32,
    ct: &CancellationToken,
    max_topics: i32,
    topic_attempts: i32,
) -> Result<PageOutcome, Cancelled> {
    trackers::check(ct)?;
    let c = conf();
    let source = c.Rutracker.rq_host();
    if let Some(until) = forum::retry_at(&source) {
        return Ok(PageOutcome::Deferred(until));
    }
    let start = if page == 0 {
        String::new()
    } else {
        format!("&start={}", i64::from(page) * 50)
    };
    let url = format!("{source}/forum/viewforum.php?f={cat}{start}");
    let req = Req::new().useproxy(c.Rutracker.useproxy).cancel(ct);
    let html = forum::get(&source, &url, &req).await;
    trackers::check(ct)?;
    let Some(html) = html else {
        let outcome =
            forum::retry_at(&source).map_or(PageOutcome::Unavailable, PageOutcome::Deferred);
        return Ok(outcome.record());
    };
    let Some(list) = parser::parse_listing(&html, cat) else {
        return Ok(PageOutcome::Incomplete.record());
    };
    let mut torrents = list.torrents;
    if max_topics > 0 && torrents.len() > max_topics as usize {
        torrents.truncate(max_topics as usize);
    }

    let parsed = torrents.len();
    let expected = parsed + list.unreadable;
    let delay_ms = c.Rutracker.parse_delay();
    let topic_attempts = topic_attempts.max(1);
    let req = &req;
    let source = source.as_str();
    let settings = &c.Rutracker;
    let cached_topics = &AtomicUsize::new(0);
    let topic_requests = &AtomicUsize::new(0);
    let deferred_topics = &AtomicUsize::new(0);
    let first_issue = &std::sync::OnceLock::new();
    if let Some(issue) = list.first_issue {
        let _ = first_issue.set(issue);
    }

    let processed = crab_core::fdb::upsert_counted(
        torrents,
        crab_core::fdb::by_url_or_id,
        |mut row, cached| async move {
            if parser::should_skip_topic_fetch(cached.as_ref(), &row.torrent) {
                if let Some(stored) = &cached {
                    row.restore_missing_fields(stored);
                }
                cached_topics.fetch_add(1, Ordering::Relaxed);
                return Some(row);
            }
            let t = &mut row.torrent;
            let url = settings.rq_host_uri(&t.url);
            let defer = |pause: forum::TopicPause| {
                deferred_topics.fetch_add(1, Ordering::Relaxed);
                let reason = format!("HTTP {}, retry after {}", pause.status, pause.until);
                first_issue.get_or_init(|| topic_issue(&url, &reason));
            };
            if let Some(pause) = forum::topic_pause(&url) {
                defer(pause);
                return None;
            }
            for attempt in 1..=topic_attempts {
                if ct.is_cancelled() {
                    return None;
                }
                if forum::retry_at(source).is_some() {
                    first_issue.get_or_init(|| topic_issue(&t.url, "forum requests paused"));
                    return None;
                }
                if delay_ms > 0 && trackers::sleep(delay_ms as u64, ct).await.is_err() {
                    return None;
                }
                topic_requests.fetch_add(1, Ordering::Relaxed);
                let issue = match forum::topic(source, &url, req).await {
                    Err(forum::ReadError::Topic(pause)) => {
                        defer(pause);
                        return None;
                    }
                    Err(forum::ReadError::Forum) => {
                        first_issue.get_or_init(|| topic_issue(&t.url, "forum requests paused"));
                        return None;
                    }
                    Err(forum::ReadError::Failed(reason)) => reason,
                    Ok(html) => match parser::read_topic_details(t, &html) {
                        Ok(()) => {
                            if time::is_min(&t.createTime)
                                && cached.as_ref().is_none_or(|t| time::is_min(&t.createTime))
                            {
                                first_issue.get_or_init(|| {
                                    topic_issue(&t.url, "missing publication date")
                                });
                                return None;
                            }
                            if let Some(stored) = &cached {
                                if parser::infohash(&stored.magnet) == parser::infohash(&t.magnet) {
                                    row.restore_missing_fields(stored);
                                }
                            }
                            return Some(row);
                        }
                        Err(reason) => reason.to_owned(),
                    },
                };
                if attempt == topic_attempts || forum::retry_at(source).is_some() {
                    first_issue.get_or_init(|| topic_issue(&t.url, &issue));
                    return None;
                }
                let wait = if delay_ms > 0 { delay_ms as u64 } else { 1500 };
                if trackers::sleep(wait, ct).await.is_err() {
                    return None;
                }
            }
            None
        },
    )
    .await;

    trackers::check(ct)?;
    let complete = processed == expected;
    if !complete {
        let reason = first_issue
            .get()
            .map_or("FileDB write failed", String::as_str);
        parser_log::write(
            TRACKER_NAME,
            format!(
                "Category {cat}, page {page}: {processed}/{expected} topics processed, \
                 {} unreadable rows, {} topics not saved, cached={} topicRequests={} \
                 emptyTorrentCells={}, first issue: {reason}",
                list.unreadable,
                parsed - processed,
                cached_topics.load(Ordering::Relaxed),
                topic_requests.load(Ordering::Relaxed),
                list.empty_torrents,
            ),
        );
    } else if list.empty_torrents > 0 {
        parser_log::write(
            TRACKER_NAME,
            format!(
                "Category {cat}, page {page}: {processed} topics processed, \
                 emptyTorrentCells={} topicRequests={}",
                list.empty_torrents,
                topic_requests.load(Ordering::Relaxed),
            ),
        );
    }
    let outcome = if complete {
        PageOutcome::Complete
    } else if let Some(until) = forum::retry_at(source) {
        PageOutcome::Deferred(until)
    } else if processed + deferred_topics.load(Ordering::Relaxed) == expected {
        PageOutcome::TopicDeferred
    } else {
        PageOutcome::Incomplete
    };
    Ok(outcome.record())
}

fn topic_issue(url: &str, reason: &str) -> String {
    let id = url
        .rsplit_once("?t=")
        .map(|(_, id)| id)
        .filter(|id| id.parse::<u32>().is_ok())
        .unwrap_or("?");
    format!("topic {id}: {reason}")
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParseQ {
    page: Option<String>,
    cat: Option<String>,
    maxtopics: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CatQ {
    cat: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParseAllQ {
    cat: Option<String>,
    maxpages: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LatestQ {
    pages: Option<String>,
}

async fn h_parse(Query(q): Query<ParseQ>) -> (StatusCode, String) {
    parse_response(
        common::q_int(&q.page, 0),
        common::q_str(&q.cat),
        common::q_int(&q.maxtopics, 0),
    )
    .await
}

async fn h_update_tasks_parse(Query(q): Query<CatQ>) -> String {
    update_tasks_parse(common::q_str(&q.cat))
}

async fn h_parse_all_task(Query(q): Query<ParseAllQ>) -> String {
    parse_all_task(common::q_str(&q.cat), common::q_int(&q.maxpages, 0))
}

async fn h_parse_latest(Query(q): Query<LatestQ>) -> (StatusCode, String) {
    parse_latest_response(common::q_int(&q.pages, 5)).await
}

pub fn router() -> Router {
    Router::new()
        .route("/cron/rutracker/parse", get(h_parse).post(h_parse))
        .route(
            "/cron/rutracker/updatetasksparse",
            get(h_update_tasks_parse).post(h_update_tasks_parse),
        )
        .route(
            "/cron/rutracker/parsealltask",
            get(h_parse_all_task).post(h_parse_all_task),
        )
        .route(
            "/cron/rutracker/parselatest",
            get(h_parse_latest).post(h_parse_latest),
        )
}
