// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::{extract::Query, routing::get, Router};
use crab_core::config::{set_current, AppOptions};
use crab_core::trackers::{cycle, flat, ParseLock};
use crab_trackers_d::anibelka::{self, categories};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::test]
async fn interrupted_listing_resumes_the_unfinished_section() {
    let original = std::env::current_dir().unwrap();
    let dir = std::env::temp_dir().join(format!("crab-anibelka-cursor-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let interrupted = Arc::new(Notify::new());
    let app = Router::new().route(
        "/viewforum.php",
        get({
            let calls = calls.clone();
            let interrupted = interrupted.clone();
            move |Query(q): Query<HashMap<String, String>>| async move {
                let first_pass = {
                    let mut calls = calls.lock().unwrap();
                    calls.push(q["f"].clone());
                    calls.len() == 5
                };
                if first_pass {
                    interrupted.notify_one();
                    std::future::pending::<()>().await;
                }
                r#"<div id="pagecontent">There are no topics</div>"#
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut options = AppOptions::default();
    options.Anibelka.alias = Some(format!("http://{}", listener.local_addr().unwrap()));
    options.Anibelka.reqMinute = -1;
    options.logParsers = false;
    set_current(options);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Dropping the handler in the last section must leave it first in the next run.
    tokio::select! {
        result = anibelka::parse(0) => panic!("unexpected completion: {result}"),
        _ = interrupted.notified() => {}
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("request did not reach section 37"),
    }
    assert_eq!(*calls.lock().unwrap(), ["32", "33", "34", "36", "37"]);
    let path = "Data/temp/anibelka_parseCursor.json";
    let checkpoint = std::fs::read_to_string(path).unwrap();
    assert!(!checkpoint.contains("127.0.0.1"));
    anibelka::parse(1).await;
    assert_eq!(calls.lock().unwrap()[5..], ["32", "33", "34", "36", "37"]);
    assert_eq!(std::fs::read_to_string(path).unwrap(), checkpoint);

    anibelka::parse(0).await;
    assert_eq!(calls.lock().unwrap()[10..], ["37", "32", "33", "34", "36"]);

    // A changed source or an unreadable cursor must not skip the start.
    let mut ids: Vec<_> = categories::ids().collect();
    cycle::ForumCursor::new(path, &["different".into()]).resume(&mut ids);
    assert_eq!(ids[0], "32");
    std::fs::write(path, "{").unwrap();
    anibelka::parse(0).await;
    assert_eq!(calls.lock().unwrap()[15..], ["32", "33", "34", "36", "37"]);

    // The internal budget is a normal pause. A refusal still reports HTTP 503.
    let cursor = || cycle::ForumCursor::new(path, &["source".into()]);
    let run = |blocked: &'static str| async move {
        flat::parse_categories_with_cursor(
            "anibelka",
            &ParseLock::new(),
            0,
            categories::ids(),
            "",
            Some((cursor(), Duration::from_millis(150))),
            move |cat, _, _| async move {
                if cat == blocked {
                    std::future::pending::<()>().await;
                }
                if cat == "37" {
                    return Err("unavailable");
                }
                Ok(true)
            },
        )
        .await
    };
    let (status, log) = run("36").await;
    assert_eq!(status, 200);
    assert!(log.contains("next forum=36"));
    let (status, log) = run("none").await;
    assert_eq!(status, 503);
    assert!(log.starts_with("36 - 0\n37 - 0 / unavailable"));
    cursor().resume(&mut ids);
    assert_eq!(ids[0], "37");

    // A failed checkpoint must not silently report successful progress.
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
    let (status, log) = run("none").await;
    assert_eq!(status, 500);
    assert_eq!(log, "32 - 0\nerror: could not save forum cursor\n");

    server.abort();
    std::env::set_current_dir(original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
