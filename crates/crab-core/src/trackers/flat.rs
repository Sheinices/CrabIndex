// SPDX-License-Identifier: AGPL-3.0-or-later

//! Scheduled listing and archive jobs for trackers with a flat category/page map.

use std::fmt::Display;
use std::future::Future;
use std::time::{Duration, Instant};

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

/// Only a confirmed end of the source's page window closes the rest of a category.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageRead {
    Success,
    Failed,
    CategoryLimit,
}

impl From<bool> for PageRead {
    fn from(ok: bool) -> Self {
        if ok {
            Self::Success
        } else {
            Self::Failed
        }
    }
}

/// Run a scheduled listing page across its categories. Keep each tracker's success lines
/// compatible with existing cron clients, and propagate failed reads to HTTP and the log.
pub async fn parse_categories<F, Fut, E, R>(
    tracker: &'static str,
    lock: &ParseLock,
    page: i32,
    categories: impl IntoIterator<Item = &'static str>,
    success_suffix: &str,
    read: F,
) -> (StatusCode, String)
where
    F: Fn(String, i32, CancellationToken) -> Fut,
    Fut: Future<Output = Result<R, E>>,
    R: Into<PageRead>,
    E: Display,
{
    parse_categories_with_cursor(tracker, lock, page, categories, success_suffix, None, read).await
}

/// Opt in to a time-limited rotation on page zero. Other pages and the archive
/// never consume or move the scheduled run's cursor.
pub async fn parse_categories_with_cursor<F, Fut, E, R>(
    tracker: &'static str,
    lock: &ParseLock,
    page: i32,
    categories: impl IntoIterator<Item = &'static str>,
    success_suffix: &str,
    schedule: Option<(cycle::ForumCursor, Duration)>,
    read: F,
) -> (StatusCode, String)
where
    F: Fn(String, i32, CancellationToken) -> Fut,
    Fut: Future<Output = Result<R, E>>,
    R: Into<PageRead>,
    E: Display,
{
    let mut status = StatusCode::OK;
    let body = trackers::run_parse(tracker, lock, || async {
        let start = Instant::now();
        let ct = trackers::app_stopping();
        let mut categories: Vec<_> = categories.into_iter().collect();
        let rotation = schedule.filter(|_| page == 0).map(|(cursor, budget)| {
            cursor.resume(&mut categories);
            (cursor, tokio::time::Instant::now() + budget)
        });
        let mut lines = String::new();
        let mut succeeded = 0;
        parser_log::write(tracker, format!("Starting parse page={page}"));
        for (index, &cat) in categories.iter().enumerate() {
            let request = read(cat.to_owned(), page, ct.clone());
            let result = if let Some((_, deadline)) = &rotation {
                let Ok(result) = tokio::time::timeout_at(*deadline, request).await else {
                    let line = format!(
                        "Parse paused: time budget reached after {index}/{} categories, next forum={cat}",
                        categories.len()
                    );
                    parser_log::write(tracker, &line);
                    lines.push_str(&format!("{line}\n"));
                    return lines;
                };
                result
            } else {
                request.await
            };
            match result.map(Into::into) {
                Ok(PageRead::Success) => {
                    succeeded += 1;
                    lines.push_str(&format!("{cat} - {page}{success_suffix}\n"));
                }
                Ok(PageRead::CategoryLimit) => {
                    lines.push_str(&format!("{cat} - {page} / skipped (portal limit)\n"));
                }
                Ok(PageRead::Failed) => {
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
            // Commit before awaiting another page. A cancelled request or a
            // source pause leaves the interrupted category first for next time.
            if let Some((cursor, _)) = &rotation {
                let next = categories[(index + 1) % categories.len()];
                if let Err(error) = cursor.advance(next) {
                    status = StatusCode::INTERNAL_SERVER_ERROR;
                    parser_log::write(tracker, format!("Saving forum cursor failed: {error}"));
                    lines.push_str("error: could not save forum cursor\n");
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

fn settle_category_tail(
    map: &mut TaskMap,
    cat: &str,
    first: i32,
    cycle: &cycle::ParseAllCycleState,
) -> i64 {
    let mut skipped = 0;
    for slot in map.get_mut(cat).into_iter().flatten() {
        if slot.page >= first && cycle::is_pending_in_cycle(slot, cycle) {
            cycle::mark_done_in_cycle(slot, cycle);
            skipped += 1;
        }
    }
    skipped
}

/// Resumable full crawl over every pending slot of a flat task map.
///
/// `delay_ms` is re-read before every page; `parse_page(cat, page, ct)` returns whether the
/// slot counts as a success for the cycle.
pub async fn flat_parse_all<D, F, Fut, E, R>(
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
    Fut: Future<Output = Result<R, E>>,
    R: Into<PageRead>,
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
            let mut pending = Vec::new();
            for (cat, slots) in g.iter() {
                let mut pages: Vec<_> = slots
                    .iter()
                    .filter(|slot| cycle::is_pending_in_cycle(slot, &cyc))
                    .map(|slot| slot.page)
                    .collect();
                pages.sort_unstable();
                pending.push((cat.clone(), pages));
            }
            (cyc, pending)
        };
        let total = pending.iter().map(|(_, pages)| pages.len() as i64).sum();
        let mut done = 0i64;
        let mut failed = 0;
        trackers::report_progress(tracker, "ParseAllTask", 0, total, None, None);

        for (cat, pages) in pending {
            for page in pages {
                trackers::check(&ct)?;
                trackers::yield_to_hourly_parse_and_throttle(lock, tracker, delay_ms(), &ct)
                    .await?;
                let read: PageRead = parse_page(cat.clone(), page, ct.clone())
                    .await
                    .map_err(Into::into)?
                    .into();
                trackers::note_request(tracker);

                let mut g = tasks.lock();
                if read == PageRead::CategoryLimit {
                    let skipped = settle_category_tail(&mut g, &cat, page, &cyc);
                    for _ in 0..skipped {
                        trackers::report_page_outcome(tracker, trackers::PageOutcome::Skipped);
                    }
                    done += skipped;
                    parser_log::write(
                        tracker,
                        format!("ParseAllTask cat={cat} limit at page={page}, skipped={skipped}"),
                    );
                    cycle::persist_after_page(&cycle_path, Some(&cyc), task_path, &*g);
                    trackers::report_progress(
                        tracker,
                        "ParseAllTask",
                        done,
                        total,
                        Some(&cat),
                        Some(page),
                    );
                    break;
                }

                if let Some(slot) = find_slot(&mut g, &cat, page) {
                    let outcome =
                        cycle::note_attempt(tracker, slot, &cyc, read == PageRead::Success);
                    if outcome == trackers::PageOutcome::Failed {
                        failed += 1;
                    }
                }
                done += 1;
                trackers::report_progress(
                    tracker,
                    "ParseAllTask",
                    done,
                    total,
                    Some(&cat),
                    Some(page),
                );
                cycle::persist_after_page_if_needed(
                    &cycle_path,
                    Some(&cyc),
                    task_path,
                    &*g,
                    done,
                    total,
                );
            }
        }
        anyhow::ensure!(failed == 0, "{failed} pages remain incomplete");
        Ok::<(), anyhow::Error>(())
    };
    let r = run.await;
    persist(task_path, &*tasks.lock());
    r
}

/// First `pages` slots (by page) of every category; marks successful pages done in the
/// active cycle. Returns one `"{cat} - {page}"` line per success.
pub async fn flat_parse_latest<D, F, Fut, E, R>(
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
    Fut: Future<Output = Result<R, E>>,
    R: Into<PageRead>,
    E: Into<anyhow::Error>,
{
    flat_parse_latest_response(tracker, tasks, task_path, lock, delay_ms, pages, parse_page)
        .await
        .1
}

/// Keep the lock and disabled responses compatible while allowing a parser to report
/// an upstream error to cron.
pub async fn run_parse_response<F, Fut>(
    tracker: &str,
    lock: &ParseLock,
    action: F,
) -> (StatusCode, String)
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = (StatusCode, String)>,
{
    let mut status = StatusCode::OK;
    let body = trackers::run_parse(tracker, lock, || async {
        let (code, body) = action().await;
        status = code;
        body
    })
    .await;
    (status, body)
}

pub async fn run_latest_response<F, Fut>(
    starter: &dyn trackers::ParseAllStarter,
    lock: &LatestLock,
    action: F,
) -> (StatusCode, String)
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = (StatusCode, String)>,
{
    let mut status = StatusCode::OK;
    let body = trackers::run_parse_latest(starter, lock, || async {
        let (code, body) = action().await;
        status = code;
        if !code.is_success() && body.trim().is_empty() {
            "no pages processed successfully".into()
        } else {
            body
        }
    })
    .await;
    if body == trackers::PAUSED_RESULT {
        status = StatusCode::SERVICE_UNAVAILABLE;
    }
    (status, body)
}

pub async fn flat_parse_latest_response<D, F, Fut, E, R>(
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
    Fut: Future<Output = Result<R, E>>,
    R: Into<PageRead>,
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
                let read: PageRead = parse_page(cat.clone(), page, ct.clone())
                    .await
                    .map_err(Into::into)?
                    .into();
                attempted += 1;
                trackers::note_request(tracker);
                if read == PageRead::CategoryLimit {
                    settle_category_tail(&mut tasks.lock(), &cat, page, &cyc);
                    log.push_str(&format!("{cat} - {page} / skipped (portal limit)\n"));
                    break;
                }
                if read == PageRead::Success {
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
