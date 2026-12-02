// SPDX-License-Identifier: AGPL-3.0-or-later

//! Scheduled listing and archive jobs for trackers with a flat category/page map.

use std::fmt::Display;
use std::future::Future;
use std::time::Instant;

use axum::http::StatusCode;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::models::{TaskMap, TaskParse};
use crate::parsing::parser_log;
use crate::trackers::{self, cycle, LatestLock, ParseLock};

/// Write a task map (indented JSON, atomic). Errors are ignored.
pub fn persist<T: serde::Serialize + ?Sized>(path: &str, value: &T) {
    let _ = cycle::write_json_atomic(path, value);
}

/// Seconds elapsed, one decimal.
pub fn took(start: Instant) -> String {
    format!("{:.1}", start.elapsed().as_secs_f64())
}

/// Run a scheduled listing page across its categories. Keep each tracker's success lines
/// compatible with existing cron clients, and propagate failed reads to HTTP and the log.
pub async fn parse_categories<F, Fut, E>(
    tracker: &'static str,
    lock: &ParseLock,
    check_disabled: bool,
    page: i32,
    categories: impl IntoIterator<Item = &'static str>,
    success_suffix: &str,
    read: F,
) -> (StatusCode, String)
where
    F: Fn(String, i32, CancellationToken) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
    E: Display,
{
    let mut status = StatusCode::OK;
    let body = trackers::run_parse(tracker, lock, check_disabled, || async {
        let start = Instant::now();
        let ct = trackers::app_stopping();
        let categories: Vec<_> = categories.into_iter().collect();
        let mut lines = String::new();
        let mut succeeded = 0;
        parser_log::write(tracker, format!("Starting parse page={page}"));
        for cat in &categories {
            match read((*cat).to_owned(), page, ct.clone()).await {
                Ok(true) => {
                    succeeded += 1;
                    lines.push_str(&format!("{cat} - {page}{success_suffix}\n"));
                }
                Ok(false) => {
                    status = StatusCode::BAD_GATEWAY;
                    let line = format!("{cat} - {page} / False");
                    parser_log::write(tracker, &line);
                    lines.push_str(&format!("{line}\n"));
                }
                Err(error) => {
                    status = StatusCode::SERVICE_UNAVAILABLE;
                    let line = format!("{cat} - {page} / {error}");
                    parser_log::write(tracker, &line);
                    lines.push_str(&format!("{line}\n"));
                    break;
                }
            }
        }
        parser_log::write(
            tracker,
            format!(
                "Parse finished: {succeeded}/{} categories processed in {}s",
                categories.len(),
                took(start)
            ),
        );
        lines
    })
    .await;
    (status, body)
}

fn find_slot<'a>(map: &'a mut TaskMap, cat: &str, page: i32) -> Option<&'a mut TaskParse> {
    map.get_mut(cat)
        .and_then(|v| v.iter_mut().find(|x| x.page == page))
}

/// Resumable full crawl over every pending slot of a flat task map.
///
/// `delay_ms` is re-read before every page; `parse_page(cat, page, ct)` returns whether the
/// slot counts as a success for the cycle.
pub async fn flat_parse_all<D, F, Fut, E>(
    tracker: &'static str,
    tasks: &'static Mutex<TaskMap>,
    task_path: &'static str,
    lock: &'static ParseLock,
    delay_ms: D,
    ct: CancellationToken,
    parse_page: F,
) -> anyhow::Result<()>
where
    D: Fn() -> i32,
    F: Fn(String, i32, CancellationToken) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
    E: Into<anyhow::Error>,
{
    let cycle_path = cycle::cycle_path_for_tracker(tracker);
    let run = async {
        let (cyc, pending) = {
            let mut g = tasks.lock();
            let (cyc, map_count, pending_count) = cycle::begin_flat_full_run(tracker, &mut g);
            parser_log::write(
                tracker,
                format!(
                    "ParseAllTask start {}",
                    cycle::format_start_log(&cyc, pending_count, map_count)
                ),
            );
            let pending: Vec<(String, i32)> = g
                .iter()
                .flat_map(|(k, v)| {
                    v.iter()
                        .filter(|p| cycle::is_pending_in_cycle(p, &cyc))
                        .map(move |p| (k.clone(), p.page))
                })
                .collect();
            (cyc, pending)
        };
        let total = pending.len() as i64;
        let mut done = 0i64;
        trackers::report_progress(tracker, "ParseAllTask", 0, total, None, None);

        for (cat, page) in pending {
            trackers::check(&ct)?;
            trackers::yield_to_hourly_parse_and_throttle(lock, tracker, delay_ms(), &ct).await?;

            let res = parse_page(cat.clone(), page, ct.clone())
                .await
                .map_err(Into::into)?;
            trackers::note_request(tracker);
            trackers::report_page_outcome(tracker, "ParseAllTask", res);

            let mut g = tasks.lock();
            if let Some(slot) = find_slot(&mut g, &cat, page) {
                cycle::note_attempt(tracker, slot, &cyc, res);
            }
            done += 1;
            trackers::report_progress(tracker, "ParseAllTask", done, total, Some(&cat), Some(page));
            cycle::persist_after_page_if_needed(
                &cycle_path,
                Some(&cyc),
                task_path,
                &*g,
                done,
                total,
            );
        }
        Ok::<(), anyhow::Error>(())
    };
    let r = run.await;
    persist(task_path, &*tasks.lock());
    r
}

/// First `pages` slots (by page) of every category; marks successful pages done in the
/// active cycle. Returns one `"{cat} - {page}"` line per success.
pub async fn flat_parse_latest<D, F, Fut, E>(
    tracker: &'static str,
    tasks: &'static Mutex<TaskMap>,
    task_path: &'static str,
    lock: &'static ParseLock,
    delay_ms: D,
    pages: i32,
    parse_page: F,
) -> String
where
    D: Fn() -> i32,
    F: Fn(String, i32, CancellationToken) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
    E: Into<anyhow::Error>,
{
    flat_parse_latest_response(tracker, tasks, task_path, lock, delay_ms, pages, parse_page)
        .await
        .1
}

pub async fn run_latest_response<F, Fut>(
    tracker: &str,
    lock: &LatestLock,
    check_disabled: bool,
    action: F,
) -> (StatusCode, String)
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = (StatusCode, String)>,
{
    let mut status = StatusCode::OK;
    let body = trackers::run_parse_latest(tracker, lock, check_disabled, || async {
        let (code, body) = action().await;
        status = code;
        if !code.is_success() && body.trim().is_empty() {
            "no pages processed successfully".into()
        } else {
            body
        }
    })
    .await;
    (status, body)
}

pub async fn flat_parse_latest_response<D, F, Fut, E>(
    tracker: &'static str,
    tasks: &'static Mutex<TaskMap>,
    task_path: &'static str,
    lock: &'static ParseLock,
    delay_ms: D,
    pages: i32,
    parse_page: F,
) -> (StatusCode, String)
where
    D: Fn() -> i32,
    F: Fn(String, i32, CancellationToken) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
    E: Into<anyhow::Error>,
{
    let mut status = StatusCode::OK;
    let mut log = String::new();
    let ct = trackers::app_stopping();
    let run = async {
        let sw = Instant::now();
        parser_log::write(tracker, format!("Starting ParseLatest pages={pages}"));

        let (cyc, plan) = {
            let mut g = tasks.lock();
            let cyc = cycle::load_flat_active_cycle(tracker, &mut g);
            let plan: Vec<(String, Vec<i32>)> = g
                .iter()
                .map(|(k, v)| {
                    let mut ps: Vec<i32> = v.iter().map(|x| x.page).collect();
                    ps.sort();
                    ps.truncate(pages.max(0) as usize);
                    (k.clone(), ps)
                })
                .collect();
            (cyc, plan)
        };

        let mut attempted = 0;
        let mut succeeded = 0;
        for (cat, ps) in plan {
            for page in ps {
                trackers::yield_to_hourly_parse_and_throttle(lock, tracker, delay_ms(), &ct)
                    .await?;
                let res = parse_page(cat.clone(), page, ct.clone())
                    .await
                    .map_err(Into::into)?;
                attempted += 1;
                trackers::note_request(tracker);
                if res {
                    succeeded += 1;
                    if let Some(slot) = find_slot(&mut tasks.lock(), &cat, page) {
                        cycle::mark_done_in_cycle(slot, &cyc);
                    }
                    log.push_str(&format!("{cat} - {page}\n"));
                } else {
                    status = StatusCode::BAD_GATEWAY;
                }
            }
        }

        cycle::save_state(&cycle::cycle_path_for_tracker(tracker), &cyc);
        parser_log::write(
            tracker,
            format!(
                "ParseLatest finished: {succeeded}/{attempted} pages processed in {}s",
                took(sw)
            ),
        );
        Ok::<(), anyhow::Error>(())
    };
    if let Err(e) = run.await {
        status = StatusCode::SERVICE_UNAVAILABLE;
        parser_log::write(tracker, format!("ParseLatest Error: {e}"));
        log.push_str(&format!("error: {e}\n"));
    }
    persist(task_path, &*tasks.lock());
    (status, log)
}
