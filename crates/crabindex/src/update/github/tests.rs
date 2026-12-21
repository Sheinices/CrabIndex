// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

// Use raw responses to reproduce a peer dropping a connection mid-body.
async fn fixture(replies: &[&'static str]) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/archive", server.local_addr().unwrap());
    let replies = replies.to_vec();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in replies {
            let (socket, _) = server.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(stream.read_line(&mut headers).await.unwrap() > 0);
            }
            requests.push(headers.to_ascii_lowercase());
            stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
        requests
    });
    (url, task)
}

fn transfer(url: &str) -> Transfer<'_> {
    Transfer {
        kind: Kind::Archive,
        name: "test.tar.gz",
        url,
        size: 6,
    }
}

fn local_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap()
}

const INTERRUPTED: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc";
const COMPLETE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef";

#[tokio::test]
async fn retries_a_disconnect_before_headers_without_showing_the_signed_url() {
    let (url, task) = fixture(&["", COMPLETE]).await;
    let signed = format!("{url}?signature=secret");
    let messages = Mutex::new(Vec::new());
    let data = transfer(&signed)
        .fetch(&local_client(), |_, message| {
            if let Some(message) = message {
                messages.lock().unwrap().push(message);
            }
        })
        .await
        .unwrap();
    assert_eq!(data, b"abcdef");
    assert_eq!(task.await.unwrap().len(), 2);
    let messages = messages.lock().unwrap().join("\n");
    assert!(messages.contains("2 из 8"));
    assert!(!messages.contains("secret"));
}

#[tokio::test]
async fn metadata_retries_are_bounded_and_always_start_from_zero() {
    let (url, task) = fixture(&[INTERRUPTED, INTERRUPTED, INTERRUPTED]).await;
    let request = Transfer {
        kind: Kind::Metadata,
        ..transfer(&url)
    };
    let error = request.fetch(&local_client(), |_, _| {}).await.unwrap_err();
    assert!(error.contains("попыток: 3"), "{error}");
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
    for headers in requests {
        assert!(!headers.contains("range:"));
        assert!(headers.contains("application/vnd.github+json"));
    }
}

#[tokio::test]
async fn resumes_an_interrupted_archive() {
    let rest = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef";
    let (url, task) = fixture(&[INTERRUPTED, rest]).await;
    let messages = Mutex::new(Vec::new());
    let result = transfer(&url)
        .fetch(&local_client(), |offset, message| {
            if let Some(message) = message {
                messages.lock().unwrap().push((offset, message));
            }
        })
        .await
        .unwrap();
    assert_eq!(result, b"abcdef");
    let requests = task.await.unwrap();
    assert!(!requests[0].contains("range:"));
    assert!(requests[1].contains("range: bytes=3-"));
    let messages = messages.lock().unwrap();
    assert_eq!(messages[0].0, 3);
    assert!(messages[0].1.contains("2 из 8"));
}

#[tokio::test]
async fn starts_over_if_server_does_not_support_ranges() {
    let (url, task) = fixture(&[INTERRUPTED, COMPLETE]).await;
    let data = transfer(&url)
        .fetch(&local_client(), |_, _| {})
        .await
        .unwrap();
    assert_eq!(data, b"abcdef");
    assert!(task.await.unwrap()[1].contains("range: bytes=3-"));
}

#[tokio::test]
async fn wrong_range_is_discarded_before_retry() {
    let wrong = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/6\r\nContent-Length: 3\r\n\r\ncde";
    let (url, task) = fixture(&[INTERRUPTED, wrong, COMPLETE]).await;
    let data = transfer(&url)
        .fetch(&local_client(), |_, _| {})
        .await
        .unwrap();
    assert_eq!(data, b"abcdef");
    assert!(!task.await.unwrap()[2].contains("range:"));
}

#[tokio::test]
async fn temporary_http_failure_does_not_lose_the_checksums_request() {
    let (url, task) = fixture(&[
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
        COMPLETE,
    ])
    .await;
    let request = Transfer {
        kind: Kind::Checksums,
        ..transfer(&url)
    };
    assert_eq!(
        request.fetch(&local_client(), |_, _| {}).await.unwrap(),
        b"abcdef"
    );
    assert!(!task.await.unwrap()[1].contains("range:"));
}

#[tokio::test]
async fn refuses_to_retry_an_api_limit_before_the_server_allows_it() {
    let (url, task) =
        fixture(&["HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n"]).await;
    let request = Transfer {
        kind: Kind::Metadata,
        ..transfer(&url)
    };
    let error = request.fetch(&local_client(), |_, _| {}).await.unwrap_err();
    assert!(error.contains("429"));
    assert!(error.contains("60 с"));
    assert_eq!(task.await.unwrap().len(), 1);
}

#[test]
fn retry_after_accepts_seconds_and_http_dates() {
    assert_eq!(retry_after("15"), Some(Duration::from_secs(15)));
    assert_eq!(
        retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
        Some(Duration::ZERO)
    );
    assert!(retry_after("invalid").is_none());
}

#[tokio::test]
async fn permanent_errors_and_long_retry_after_do_not_loop() {
    for (reply, expected) in [
        ("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n", "404"),
        (
            "HTTP/1.1 429 Slow Down\r\nRetry-After: 600\r\nContent-Length: 0\r\n\r\n",
            "600",
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nabcdefg",
            "размер",
        ),
    ] {
        let (url, task) = fixture(&[reply]).await;
        let err = transfer(&url)
            .fetch(&local_client(), |_, _| panic!("unexpected retry"))
            .await
            .unwrap_err();
        assert!(err.contains(expected), "{err}");
        task.await.unwrap();
    }
}

#[test]
fn checks_release_urls_before_connecting() {
    for url in [
        "https://github.com/Sheinices/CrabIndex/releases/download/v1.5.9/asset",
        "https://api.github.com/repos/sheinices/crabindex/releases/latest",
        "https://release-assets.githubusercontent.com/asset?signature=secret",
    ] {
        assert!(trusted(&Url::parse(url).unwrap()));
    }
    for url in [
        "http://github.com/asset",
        "https://github.com.invalid/asset",
        "https://user@github.com/asset",
        "https://github.com:8443/asset",
        "https://127.0.0.1/asset",
    ] {
        assert!(!trusted(&Url::parse(url).unwrap()));
    }
}
