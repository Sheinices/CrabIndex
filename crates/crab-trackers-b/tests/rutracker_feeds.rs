// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::extract::{Path, Query};
use axum::{routing::get, Router};
use crab_core::config::{set_current, AppOptions};
use crab_core::fdb;
use crab_trackers_b::rutracker::{self, categories};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Default)]
struct Calls {
    feeds: Vec<String>,
    listings: Vec<String>,
    new_release: bool,
    listing_unavailable: bool,
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn atom(cat: &str, new_release: bool) -> String {
    let mut entries = String::new();
    if cat == "259" {
        let last = if new_release { 43 } else { 42 };
        for id in 41..=last {
            let hour = if id == 43 { 23 } else { 22 };
            entries.push_str(&format!(
                r#"<entry><id>tag:rto.feed,2026-12-12:/t/{id}</id>
                <title>Match {id} / Highlights [2026, HDTV]</title>
                <updated>2026-12-12T{hour}:00:00Z</updated>
                <link rel="enclosure" href="magnet:?xt=urn:btih:{HASH}"/></entry>"#
            ));
        }
    }
    format!(
        r#"<feed xmlns="http://www.w3.org/2005/Atom">
        <id>tag:rto.feed,2000:/f/{cat}</id>{entries}</feed>"#
    )
}

fn listing() -> String {
    // Archive titles can differ from the feed. Only the requested topic
    // IDs may be enriched, never unrelated items on page 0.
    let mut html = String::new();
    for id in [41, 42, 43] {
        html.push_str(&format!(
            r#"<tr><div class="torTopic"><a id="tt-{id}">On site {id}</a></div>
            <span class="seedmed"><b>{id}</b></span>
            <span class="leechmed">3</span>
            <a class="dl-stub">2&nbsp;GB</a>
            <p>2026-12-13 00:00</p></tr>"#
        ));
    }
    html
}

#[tokio::test]
async fn scheduled_parse_covers_all_forums_and_enriches_two_topics_with_one_listing() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-feeds-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let source = Router::new()
        .route(
            "/feeds/:file",
            get({
                let calls = calls.clone();
                move |Path(file): Path<String>| async move {
                    let cat = file.strip_suffix(".atom").unwrap();
                    let mut state = calls.lock().unwrap();
                    state.feeds.push(cat.to_owned());
                    atom(cat, state.new_release)
                }
            }),
        )
        .route(
            "/forum/viewforum.php",
            get({
                let calls = calls.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    let mut state = calls.lock().unwrap();
                    state.listings.push(q["f"].clone());
                    if state.listing_unavailable {
                        return "<html>Maintenance</html>".to_owned();
                    }
                    listing()
                }
            }),
        );
    let upstream = serve(source).await;
    let mut config = AppOptions::default();
    config.Rutracker.feedUrl = Some(format!("{upstream}/feeds"));
    config.Rutracker.alias = Some(upstream);
    config.Rutracker.reqMinute = -1;
    config.logParsers = false;
    config.flaresolverr.enable = false;
    set_current(config);
    let api = serve(rutracker::router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("{api}/cron/rutracker/parse");
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.feeds.len(), 242);
        let ids: HashSet<_> = requests.feeds.iter().map(String::as_str).collect();
        assert_eq!(ids, categories::ids().into_iter().collect());
        assert_eq!(requests.listings, ["259"]);
    }

    let response = client.get(format!("{url}?cat=259")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(calls.lock().unwrap().feeds.len(), 243);
    assert_eq!(calls.lock().unwrap().listings, ["259"]);
    assert_eq!(fdb::master_db_snapshot().len(), 2);
    for id in [41, 42] {
        let name = format!("Match {id}");
        let key = fdb::key_db(&name, "");
        let saved = fdb::read_shard(&fdb::path_db(&key)).unwrap();
        let row = &saved[&format!("https://rutracker.org/forum/viewtopic.php?t={id}")];
        assert_eq!(row.name, name);
        assert_eq!(row.types, ["sport"]);
        assert_eq!(row.size, 2_147_483_648.0);
        assert_eq!((row.sid, row.pir), (id, 3));
        assert!(row.magnet.ends_with(HASH));
        assert_eq!(row.createTime.to_rfc3339(), "2026-12-12T22:00:00+00:00");
    }

    // A newer release bypasses the previous visit's cooldown. If HTML is
    // unavailable the feed still commits and a replay can fill the gaps.
    {
        let mut state = calls.lock().unwrap();
        state.new_release = true;
        state.listing_unavailable = true;
    }
    let filtered = format!("{url}?cat=259");
    assert_eq!(client.get(&filtered).send().await.unwrap().status(), 200);
    assert_eq!(calls.lock().unwrap().listings, ["259", "259"]);
    let key = fdb::key_db("Match 43", "");
    let path = fdb::path_db(&key);
    let topic = "https://rutracker.org/forum/viewtopic.php?t=43";
    let partial = &fdb::read_shard(&path).unwrap()[topic];
    assert!(partial.magnet.ends_with(HASH));
    assert_eq!((partial.size, partial.sid), (0.0, 0));

    calls.lock().unwrap().listing_unavailable = false;
    assert_eq!(client.get(&filtered).send().await.unwrap().status(), 200);
    let complete = &fdb::read_shard(&path).unwrap()[topic];
    assert_eq!((complete.size, complete.sid), (2_147_483_648.0, 43));
    assert_eq!(complete.createTime, partial.createTime);
    assert_eq!(fdb::master_db_snapshot().len(), 3);

    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
