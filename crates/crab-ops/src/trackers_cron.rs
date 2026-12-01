// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Hourly announce-list builder: collects `tr=` announce URLs from every magnet in
//! FileDB, probes them (HTTP HEAD-ish GET / UDP send) and writes the reachable ones to
//! `wwwroot/trackers.txt`. Runs only when every shard is kept in memory
//! (`evercache.enable` with `validHour <= 0`).

use crab_core::log::{self, cat};
use crab_core::{conf, fdb, rx, util};
use indexmap::IndexSet;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::sleep_ct;

const EXPORT_PATH: &str = "wwwroot/trackers.txt";
static EXPORT_READY: AtomicBool = AtomicBool::new(false);

pub fn prepare_export() {
    match clean_existing_export(EXPORT_PATH) {
        Ok(()) => EXPORT_READY.store(true, Ordering::Release),
        Err(e) => log::error(cat::HOST, format!("Unable to verify trackers.txt: {e}")),
    }
}

pub fn export_ready() -> bool {
    EXPORT_READY.load(Ordering::Acquire)
}

pub fn spawn_worker(shutdown: CancellationToken) {
    tokio::spawn(async move {
        log::info(cat::TRACKERS, "trackers worker started");
        run(shutdown).await;
    });
}

/// Announce URLs worth probing from one magnet (already decoded / lowercased / filtered).
pub fn candidate_trackers(magnet: &str) -> Vec<String> {
    let Some(query) = magnet.strip_prefix("magnet:?") else {
        return Vec::new();
    };
    url::form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key == "tr")
        .filter_map(|(_, address)| public_announce(&address))
        .collect()
}

/// Export only conventional public endpoints. Query strings, userinfo and
/// custom paths may carry account-specific keys, even on an otherwise public host.
fn public_announce(address: &str) -> Option<String> {
    let address = address.trim();
    let parsed = url::Url::parse(address).ok()?;
    let host = parsed.host_str()?;
    if !matches!(parsed.scheme(), "http" | "https" | "udp")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || address.contains(['[', ' ', '%', '@', '\\'])
        || host.eq_ignore_ascii_case("torrentsmd.eu")
        || host.to_ascii_lowercase().ends_with(".torrentsmd.eu")
    {
        return None;
    }
    // Keep the existing explicit-port requirement, including default ports
    // which Url normalizes away. Rebuild the path from the parsed components.
    let location = address.split_once("://")?.1;
    let (authority, path) = location.split_once('/').unwrap_or((location, ""));
    if !matches!(path, "" | "announce" | "announce.php") {
        return None;
    }
    let (_, port) = authority.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    Some(format!(
        "{}://{}:{}{}",
        parsed.scheme(),
        host.to_ascii_lowercase(),
        port,
        parsed.path()
    ))
}

/// Older installations may already have exported a private URL. Filter the
/// existing file before serving it, even when the full-cache worker is disabled.
fn clean_existing_export(path: &str) -> std::io::Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut clean = String::new();
    for line in existing.lines().filter_map(public_announce) {
        clean.push_str(&line);
        clean.push('\n');
    }
    if existing != clean {
        crab_core::config::write_atomically(path, &clean)?;
    }
    Ok(())
}

async fn check(tracker: &str) -> bool {
    if util::is_blank(tracker) || tracker.contains('[') {
        return false;
    }
    if tracker.starts_with("http") {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(7))
            .build()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        return client.get(tracker).send().await.is_ok();
    }
    if tracker.starts_with("udp:") {
        let t = tracker.replace("udp://", "");
        let host = t
            .split(':')
            .next()
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        let port: u16 = if t.contains(':') {
            match t
                .split(':')
                .nth(1)
                .unwrap_or("")
                .split('/')
                .next()
                .unwrap_or("")
                .parse()
            {
                Ok(p) => p,
                Err(_) => return false,
            }
        } else {
            6969
        };
        let uri = rx::group(&t, "^[^/]/(.*)", 1);
        let payload = format!("GET /{uri} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let fut = async move {
            let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
            sock.connect((host.as_str(), port)).await.ok()?;
            sock.send(payload.as_bytes()).await.ok()
        };
        return matches!(
            tokio::time::timeout(Duration::from_secs(7), fut).await,
            Ok(Some(_))
        );
    }
    false
}

async fn build_list(ct: &CancellationToken) -> std::io::Result<usize> {
    let mut trackers: IndexSet<String> = IndexSet::new();
    // one probe per distinct announce URL per run
    let mut probed: HashMap<String, bool> = HashMap::new();
    for (key, _) in fdb::master_db_snapshot() {
        if ct.is_cancelled() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        for t in fdb::open_read(&key, false, true).values() {
            if t.magnet.is_empty() {
                continue;
            }
            for tracker in candidate_trackers(&t.magnet) {
                let ok = match probed.get(&tracker) {
                    Some(v) => *v,
                    None => {
                        let v = check(&tracker).await;
                        probed.insert(tracker.clone(), v);
                        v
                    }
                };
                if ok {
                    trackers.insert(tracker);
                }
            }
        }
    }
    std::fs::create_dir_all("wwwroot")?;
    let mut body = String::new();
    for t in &trackers {
        body.push_str(t);
        body.push('\n');
    }
    crab_core::config::write_atomically(EXPORT_PATH, &body)?;
    EXPORT_READY.store(true, Ordering::Release);
    Ok(trackers.len())
}

pub async fn run(ct: CancellationToken) {
    if !sleep_ct(Duration::from_secs(20), &ct).await {
        return;
    }
    while !ct.is_cancelled() {
        let c = conf();
        if !c.evercache.enable || c.evercache.validHour > 0 {
            if !sleep_ct(Duration::from_secs(60), &ct).await {
                return;
            }
            continue;
        }
        if !sleep_ct(Duration::from_secs(3600), &ct).await {
            return;
        }
        log::info(
            cat::TRACKERS,
            format!(
                "start / {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
            ),
        );
        match build_list(&ct).await {
            Ok(n) => log::info(
                cat::TRACKERS,
                format!(
                    "end / {} wrote {n} trackers to wwwroot/trackers.txt",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                ),
            ),
            Err(e) => log::error(cat::TRACKERS, format!("error / {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_cleans_the_previous_export() {
        let dir = std::env::temp_dir().join(format!("crab-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("trackers.txt");
        std::fs::write(
            &file,
            "udp://public.test:80/announce\nhttps://private.test:443/announce?passkey=x\n",
        )
        .unwrap();
        clean_existing_export(file.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "udp://public.test:80/announce\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn candidates_are_filtered() {
        let m = "magnet:?xt=urn:btih:abc&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce\
                 &tr=http%3A%2F%2FBT.Example.com%3A80%2Fannounce%3Fpasskey%3Dx\
                 &tr=http%3A%2F%2Fnoport.example.com%2Fannounce\
                 &tr=http%3A%2F%2Fa.com%3A80%2Fx%2Fannounce\
                 &tr=udp%3A%2F%2F%5B2001%3Adb8%3A%3A1%5D%3A80\
                 &tr=udp%3A%2F%2Ftorrentsmd.eu%3A8080%2Fannounce";
        let c = candidate_trackers(m);
        assert_eq!(c, vec!["udp://tracker.opentrackr.org:1337/announce"]);
        assert!(candidate_trackers("magnet:?xt=urn:btih:abc").is_empty());
        assert!(public_announce("https://user:secret@example.org:443/announce").is_none());
        assert!(public_announce("https://example.org:443/announce/secret").is_none());
        assert!(public_announce("https://example.org:443/secret/../announce").is_none());
        assert_eq!(
            public_announce("https://Public.Example:443/announce.php").as_deref(),
            Some("https://public.example:443/announce.php")
        );
    }
}
