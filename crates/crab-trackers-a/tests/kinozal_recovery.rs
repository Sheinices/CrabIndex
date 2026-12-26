// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! A short post-outage turn must serve real fresh listings and leave the
//! archive and credentials intact. Everything runs against a loopback site.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::{routing::get, Router};
use chrono::{DateTime, TimeDelta, Utc};
use crab_core::config::{set_current, AppOptions};
use crab_core::net::cf;
use crab_core::trackers::{login_status, parse_status, ParseAllStarter};
use crab_core::{fdb, net};
use crab_trackers_a::kinozal;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;

#[derive(Default)]
struct Source {
    deadline: Mutex<Option<DateTime<Utc>>>,
    listings: Mutex<Vec<Option<String>>>,
    details: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl cf::ChallengeSolver for Source {
    fn retry_at(&self, _: &str) -> Option<DateTime<Utc>> {
        self.deadline.lock().filter(|at| *at > Utc::now())
    }

    fn awaiting_probe_since(&self, _: &str) -> Option<DateTime<Utc>> {
        self.deadline.lock().filter(|at| *at <= Utc::now())
    }

    fn site_available(&self, _: &str) {
        *self.deadline.lock() = None;
    }

    async fn fetch(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: &[(String, String)],
    ) -> Option<String> {
        panic!("no browser expected on an available site")
    }
}

fn encode(html: &str) -> Vec<u8> {
    net::cp1251().encode(html).0.into_owned()
}

async fn browse(
    State(site): State<Arc<Source>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Vec<u8> {
    assert_eq!(headers["cookie"], "session=test");
    assert!(!headers.contains_key("referer"));
    site.listings.lock().push(params.get("c").cloned());
    let mut html = String::from(r#"<title>Кинозал</title><a>Выход</a><table class="t_peer">"#);
    if params.is_empty() {
        html.push_str(r#"<select name="c"><option value="0" selected>All</option></select>"#);
        for (cat, id) in [(8, 7051), (37, 7052), (999, 7053)] {
            html.push_str(&format!(
                r#"<tr class="bg"><td class="bt"><img src="/pic/cat/{cat}.gif"></td>
                <td class="nam"><a href="/details.php?id={id}" class="r0">Фильм {id} / Release / 2026 / HD</a></td>
                <td class="s">1 ГБ</td><td class="sl_s">18</td>
                <td class="sl_p">1</td><td class="s">01.02.2026 в 10:30</td></tr>"#
            ));
        }
    }
    html.push_str("</table>");
    encode(&html)
}

async fn details(
    State(site): State<Arc<Source>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Vec<u8> {
    let id = &params["id"];
    let referer = headers["referer"].to_str().unwrap();
    site.details.lock().push((id.clone(), referer.into()));
    encode(&format!(
        r#"<a>Выход</a><a href="/download.php?id={id}" data-infohash="{}">download</a>"#,
        format_args!("{:040x}", id.parse::<u32>().unwrap())
    ))
}

#[tokio::test]
async fn first_turn_after_pause_reads_mixed_list_then_normal_categories_resume() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("kinozal-recovery-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let site = Arc::new(Source::default());
    let app = Router::new()
        .route("/browse.php", get(browse))
        .route(
            "/get_srv_details.php",
            get(|| async { "no hash available" }),
        )
        .route("/details.php", get(details))
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut options = AppOptions::default();
    options.Kinozal.host = origin.clone();
    options.Kinozal.reqMinute = -1;
    options.Kinozal.cookie = Some("session=test".into());
    options.flaresolverr.enable = true;
    options.flaresolverr.url = origin.clone();
    options.logParsers = false;
    set_current(options);
    cf::register_solver(site.clone());

    let deadline = Utc::now() + TimeDelta::minutes(10);
    *site.deadline.lock() = Some(deadline);
    login_status::report("kinozal", Err(login_status::SITE_VERIFICATION.into()));
    assert_eq!(kinozal::Starter.archive_retry_at(), Some(deadline));
    assert!(kinozal::parse(0).await.starts_with("paused"));
    assert!(login_status::get("kinozal").unwrap().verification_pending);
    assert!(!parse_status::snapshot().contains_key("kinozal"));
    assert!(site.listings.lock().is_empty());

    *site.deadline.lock() = Some(Utc::now() - TimeDelta::minutes(16));
    assert!(kinozal::Starter.archive_retry_at().is_none());
    let expired = Utc::now() - TimeDelta::minutes(2);
    *site.deadline.lock() = Some(expired);
    assert_eq!(
        kinozal::Starter.archive_retry_at(),
        Some(expired + TimeDelta::minutes(15))
    );
    assert_eq!(kinozal::parse_all_task(), "paused");
    assert_eq!(kinozal::update_tasks_parse().await, "paused");
    assert_eq!(kinozal::parse_latest(1).await, "paused");
    assert!(site.listings.lock().is_empty());

    let text = kinozal::parse(0).await;
    assert_eq!(text, "0 - 0\n");
    assert_eq!(*site.listings.lock(), [None]);
    assert_eq!(
        *site.details.lock(),
        [
            ("7052".to_owned(), format!("{origin}/browse.php")),
            ("7051".to_owned(), format!("{origin}/browse.php")),
        ]
    );
    assert!(kinozal::Starter.archive_retry_at().is_none());
    assert!(login_status::get("kinozal").unwrap().ok);
    let mut saved = HashMap::new();
    for (key, _) in fdb::master_db_snapshot() {
        for (url, row) in fdb::open_read(&key, false, false) {
            saved.insert(kinozal::url_id(&url), row.types);
        }
    }
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[&7051], ["movie"]);
    assert_eq!(saved[&7052], ["sport"]);

    let regular = kinozal::parse(0).await;
    assert_eq!(regular.lines().count(), 25);
    assert!(!regular.contains("False"));
    assert_eq!(site.listings.lock().len(), 26);
    assert_eq!(site.details.lock().len(), 2);
    server.abort();
    std::env::set_current_dir(original).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
