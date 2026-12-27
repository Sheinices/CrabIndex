// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Exercise the actual maintenance runner, fresh parser and archive against
//! one loopback site. The parser restores its deadlines once per process.

use axum::extract::{Query, State};
use axum::{routing::get, Router};
use chrono::{TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::models::{NestedTaskMap, TaskParse};
use crab_core::trackers::{self, cycle, ParseAllStarter};
use crab_ops::maintenance::resume;
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;

#[derive(Default)]
struct Site {
    feed: Mutex<String>,
    requests: Mutex<Vec<String>>,
    hold_hash: AtomicBool,
    request_started: Notify,
    finish_request: Notify,
}

impl Site {
    fn publish(&self, host: &str, first: i32) {
        let mut xml = String::from("<rss><channel>");
        // One more than a single fresh turn can resolve.
        for id in first..first + 13 {
            let link = format!("{host}/details.php?id={id}");
            xml.push_str(&format!(
                "<item><title>Фильм {id} / Movie {id} / 2026 / HD</title>
                <category>8</category><link>{link}</link><guid>{link}</guid>
                <pubDate>Sat, 26 Dec 2026 12:00:00 +0000</pubDate></item>"
            ));
        }
        xml.push_str("</channel></rss>");
        *self.feed.lock() = xml;
    }

    async fn hold_request(&self) {
        self.request_started.notify_one();
        self.finish_request.notified().await;
    }
}

async fn rss(State(site): State<Arc<Site>>) -> String {
    site.requests.lock().push("rss".into());
    site.feed.lock().clone()
}

async fn details(
    State(site): State<Arc<Site>>,
    Query(params): Query<HashMap<String, String>>,
) -> Vec<u8> {
    let id = params["id"].parse::<i32>().unwrap();
    site.requests.lock().push(format!("hash {id}"));
    if id >= 900 && site.hold_hash.swap(false, Ordering::SeqCst) {
        site.hold_request().await;
    }
    crab_core::net::cp1251()
        .encode(&format!("Инфо хеш: {id:040x}"))
        .0
        .into_owned()
}

async fn browse(
    State(site): State<Arc<Site>>,
    Query(params): Query<HashMap<String, String>>,
) -> Vec<u8> {
    let page = &params["page"];
    site.requests.lock().push(format!("archive {page}"));
    if page == "1" {
        site.hold_request().await;
        return crab_core::net::cp1251()
            .encode("<title>Кинозал</title><a>Выход</a>Нет активных раздач")
            .0
            .into_owned();
    }
    let mut html = String::from(r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">"#);
    for id in [900, 901] {
        html.push_str(&format!(
            r#"<tr class="bg"><td class="nam">
            <a href="/details.php?id={id}" class="r0">Архив {id} / Archive {id} / 2024 / HD</a></td>
            <td class="s">1 ГБ</td><td class="sl_s">18</td>
            <td class="sl_p">1</td><td class="s">01.02.2024 в 10:30</td></tr>"#
        ));
    }
    html.push_str("</table>");
    crab_core::net::cp1251().encode(&html).0.into_owned()
}

async fn resume_archive(expected: &str, pending: i64) {
    let result = resume::resume_with(vec![Arc::new(kinozal::Starter)]).await;
    let job = &result["jobs"][0];
    assert_eq!(job["result"], expected, "{result}");
    assert_eq!(job["pending"], pending);
    assert_eq!(job["retryAtUtc"].is_string(), expected == "paused");
}

async fn wait_for_archive() {
    timeout(Duration::from_secs(5), async {
        while !trackers::get_active_jobs().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn fresh_during_archive(site: &Site, host: &str, first: i32) {
    timeout(Duration::from_secs(5), site.request_started.notified())
        .await
        .unwrap();
    site.publish(host, first);
    let mut fresh = Box::pin(kinozal::parse(0));
    assert!(futures::poll!(&mut fresh).is_pending());
    site.finish_request.notify_one();
    let summary = timeout(Duration::from_secs(5), fresh).await.unwrap();
    assert!(
        summary.contains("saved=12") && summary.contains("remaining=1"),
        "{summary}"
    );
    wait_for_archive().await;
    resume_archive("paused", 1).await;
    let path = cycle::task_parse_path_for_tracker("kinozal");
    let map = trackers::read_json_file::<NestedTaskMap>(&path).unwrap();
    let pending = &map["8"]["&d=2024&t=1"][1];
    assert_eq!(pending.parseAllFailCount, 0);
    assert!(pending.parseAllDeferredAt.is_none());
}

#[tokio::test]
async fn fresh_releases_precede_archive_on_restart_between_pages_and_between_hashes() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("kinozal-priority-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    crab_core::ensure_data_dirs();
    let site = Arc::new(Site::default());
    let app = Router::new()
        .route("/rss.xml", get(rss))
        .route("/browse.php", get(browse))
        .route("/get_srv_details.php", get(details))
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = AppOptions::default();
    config.Kinozal.host = host.clone();
    config.Kinozal.feedUrl = Some(format!("{host}/rss.xml"));
    config.Kinozal.cookie = Some("session=test".into());
    config.Kinozal.reqMinute = -1;
    config.flaresolverr.enable = false;
    config.logParsers = false;
    set_current(config);

    let mut map = NestedTaskMap::new();
    map.entry("8".into()).or_default().insert(
        "&d=2024&t=1".into(),
        vec![TaskParse::new(1), TaskParse::new(2)],
    );
    let (cycle, _, _) = cycle::begin_nested_full_run("kinozal", &mut map);
    let path = cycle::task_parse_path_for_tracker("kinozal");
    cycle::write_json_atomic(&path, &map).unwrap();

    // At :45 the :30 HTTP 429 has expired for ten minutes. The next fresh
    // turn at :48 must get the first request, even after a service restart.
    let expired = Utc::now() - TimeDelta::minutes(10);
    cycle::write_json_atomic(
        "Data/temp/kinozal-site-pause.json",
        &json!({ "origin": host, "until": expired }),
    )
    .unwrap();
    assert_eq!(
        kinozal::Starter.archive_retry_at(),
        Some(expired + TimeDelta::minutes(15))
    );
    resume_archive("paused", 2).await;
    assert_eq!(kinozal::parse_all_task(), "paused");
    assert_eq!(kinozal::parse_latest(1).await, "paused");
    assert_eq!(kinozal::update_tasks_parse().await, "paused");
    assert!(kinozal::parse(1).await.starts_with("paused"));
    assert!(site.requests.lock().is_empty());

    site.publish(&host, 100);
    let first = kinozal::parse(0).await;
    assert!(
        first.contains("saved=12") && first.contains("remaining=1"),
        "{first}"
    );
    resume_archive("paused", 2).await;
    assert_eq!(kinozal::update_tasks_parse().await, "paused");
    assert_eq!(site.requests.lock()[0], "rss");
    assert_eq!(site.requests.lock().len(), 13);
    assert!(kinozal::parse(0).await.contains("remaining=0"));
    assert!(kinozal::Starter.archive_retry_at().is_none());
    site.requests.lock().clear();

    // A fresh tick arrives during an archive request. Finish that request,
    // process the feed and keep the second page pending without a failure.
    resume_archive("ok", 2).await;
    fresh_during_archive(&site, &host, 200).await;
    {
        let requests = site.requests.lock();
        assert_eq!(requests.len(), 14);
        assert_eq!(&requests[..2], ["archive 1", "rss"]);
        assert!(requests[2..]
            .iter()
            .all(|request| request.starts_with("hash ")));
    }

    // Interrupt page two after one hash, then resume without spending a
    // second request on that hash or losing the other release.
    assert!(kinozal::parse(0).await.contains("remaining=0"));
    site.requests.lock().clear();
    site.hold_hash.store(true, Ordering::SeqCst);
    resume_archive("ok", 1).await;
    fresh_during_archive(&site, &host, 300).await;
    assert_eq!(site.requests.lock()[2], "rss");
    assert!(kinozal::parse(0).await.contains("remaining=0"));
    resume_archive("ok", 1).await;
    wait_for_archive().await;
    let (active, pending, total) = cycle::read_cycle_progress("kinozal");
    assert_eq!(active.unwrap().CycleId, cycle.CycleId);
    assert_eq!((pending, total), (0, 2));
    let mut hashes: Vec<_> = site
        .requests
        .lock()
        .iter()
        .filter(|request| request.starts_with("hash 9"))
        .cloned()
        .collect();
    hashes.sort();
    assert_eq!(hashes, ["hash 900", "hash 901"]);
    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
