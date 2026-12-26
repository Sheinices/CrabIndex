// SPDX-License-Identifier: AGPL-3.0-or-later

//! Recent releases from the Atom feed advertised by each RuTracker forum.

use chrono::{DateTime, Duration, Utc};
use crab_core::config::TrackerSettings;
use crab_core::models::TorrentDetails;
use crab_core::parsing::{parser_log, tparse};
use crab_core::trackers::cycle;
use crab_core::{fdb, net, time, trackers};
use indexmap::IndexMap;
use parking_lot::Mutex;
use reqwest::header::{ACCEPT, RETRY_AFTER};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{categories, metadata, parser, PageOutcome, TRACKER_NAME};

const DEFAULT_FEED: &str = "https://feed.rutracker.cc/atom/f";
const ATOM_NS: &str = "http://www.w3.org/2005/Atom";
const CURSOR_PATH: &str = "Data/temp/rutracker_atomCursor.json";
static RETRY: Mutex<Option<(String, DateTime<Utc>)>> = Mutex::new(None);

// Leave five minutes for metadata and ten for the archive before the next cron tick.
pub(super) const HOURLY_BUDGET: std::time::Duration = std::time::Duration::from_secs(45 * 60);

pub(super) fn resume(base: &str, host: &str, forums: &mut [&str]) -> cycle::ForumCursor {
    let cursor = cycle::ForumCursor::new(CURSOR_PATH, &[base.to_owned(), host.to_owned()]);
    cursor.resume(forums);
    cursor
}

pub(super) fn base(settings: &TrackerSettings) -> Option<&str> {
    if let Some(url) = &settings.feedUrl {
        let base = url.trim().trim_end_matches('/');
        return (!base.is_empty()).then_some(base);
    }
    let host = url::Url::parse(&settings.host).ok()?;
    (host.host_str() == Some("rutracker.org")).then_some(DEFAULT_FEED)
}

#[derive(Deserialize)]
enum Document {
    #[serde(rename = "feed")]
    Feed {
        #[serde(rename = "@xmlns")]
        namespace: String,
        id: String,
        #[serde(rename = "entry", default)]
        entries: Vec<Entry>,
    },
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Entry {
    id: String,
    title: String,
    updated: String,
    link: Vec<Link>,
}

#[derive(Deserialize)]
struct Link {
    #[serde(rename = "@rel", default)]
    rel: String,
    #[serde(rename = "@href", default)]
    href: String,
}

fn parse_entry(
    entry: Entry,
    category: &categories::Category,
    host: &str,
) -> anyhow::Result<Option<TorrentDetails>> {
    use anyhow::{ensure, Context};

    let (_, id) = entry.id.rsplit_once(":/t/").context("missing topic ID")?;
    ensure!(
        id.parse::<i32>().is_ok_and(|n| n > 0) && id.bytes().all(|c| c.is_ascii_digit()),
        "invalid topic ID"
    );
    let title = entry.title.trim();
    let title = title.strip_prefix("[Обновлено]").unwrap_or(title).trim();
    ensure!(!title.is_empty(), "missing title");
    let updated = DateTime::parse_from_rfc3339(&entry.updated)?.to_utc();
    let Some(mut row) = parser::torrent_from_title(
        category,
        parser::topic_url(host, id),
        tparse::replace_bad_names(title),
    ) else {
        return Ok(None);
    };
    let magnet = entry
        .link
        .into_iter()
        .find(|l| l.rel == "enclosure" && parser::infohash(&l.href).is_some())
        .context("missing magnet enclosure")?;
    row.magnet = magnet.href;
    row.createTime = updated;
    Ok(Some(row))
}

fn parse(xml: &str, cat: &str, host: &str) -> anyhow::Result<parser::Listing> {
    use anyhow::{ensure, Context};

    let Document::Feed {
        namespace,
        id,
        entries,
    } = quick_xml::de::from_str(xml)?;
    ensure!(
        namespace == ATOM_NS && id.ends_with(&format!(":/f/{cat}")),
        "unexpected Atom feed for forum {cat}"
    );
    let category = categories::get(cat).context("unknown forum")?;
    let mut topics: IndexMap<String, TorrentDetails> = IndexMap::new();
    let mut unreadable = 0;
    for entry in entries {
        match parse_entry(entry, category, host) {
            Ok(Some(row)) => {
                // The feed can list several revisions of the same topic, newest first.
                if topics
                    .get(&row.url)
                    .is_none_or(|previous| row.createTime > previous.createTime)
                {
                    topics.insert(row.url.clone(), row);
                }
            }
            Ok(None) => {}
            Err(_) => unreadable += 1,
        }
    }
    Ok(parser::Listing {
        torrents: topics.into_values().collect(),
        unreadable,
        ..Default::default()
    })
}

fn merge(row: &mut TorrentDetails, stored: &TorrentDetails) {
    let Some(hash) = parser::infohash(&row.magnet) else {
        return;
    };
    if parser::infohash(&stored.magnet).as_ref() != Some(&hash) {
        return;
    }
    // A rename can merge twice: first with the old bucket, then with an
    // existing partial row in the new one. Do not lose the recovered fields.
    if stored.size > 0.0 || (row.sizeName.is_empty() && (stored.sid > 0 || stored.pir > 0)) {
        row.sid = stored.sid;
        row.pir = stored.pir;
    }
    if stored.size > 0.0 && fdb::size_from_name(&stored.sizeName) <= 0 {
        // New FileDB rows derive their byte count from the display label.
        // A legacy import may have only the numeric value.
        row.sizeName = format!("{} B", stored.size as i64);
    } else if row.sizeName.is_empty() || stored.size > 0.0 {
        row.sizeName.clone_from(&stored.sizeName);
    }
    if !time::is_min(&stored.createTime) {
        row.createTime = stored.createTime;
    }
    row.magnet.clone_from(&stored.magnet);
    if stored.ffprobe.is_some() {
        row.ffprobe.clone_from(&stored.ffprobe);
    }
}

pub(super) fn retry_time(value: Option<&str>, now: DateTime<Utc>) -> DateTime<Utc> {
    value
        .and_then(|v| net::http::retry_deadline(v, now))
        .unwrap_or(now + Duration::minutes(5))
}

enum FeedResponse {
    Body(Vec<u8>),
    Stop(PageOutcome),
}

async fn fetch_once(
    client: &reqwest::Client,
    base: &str,
    cat: &str,
) -> Result<FeedResponse, reqwest::Error> {
    let response = client
        .get(format!("{base}/{cat}.atom"))
        .header(ACCEPT, "application/atom+xml")
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        parser_log::write(TRACKER_NAME, format!("Atom forum {cat}: HTTP {status}"));
        let outcome = if matches!(status.as_u16(), 429 | 503) {
            let until = retry_time(
                response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Utc::now(),
            );
            *RETRY.lock() = Some((base.to_owned(), until));
            PageOutcome::Deferred(until)
        } else if status.is_server_error() || status.as_u16() == 403 {
            PageOutcome::Unavailable
        } else {
            PageOutcome::Incomplete
        };
        return Ok(FeedResponse::Stop(outcome));
    }
    match net::http::try_read_body(response, 2_000_000).await? {
        Some(bytes) => Ok(FeedResponse::Body(bytes)),
        None => {
            parser_log::write(
                TRACKER_NAME,
                format!("Atom forum {cat}: response too large"),
            );
            Ok(FeedResponse::Stop(PageOutcome::Incomplete))
        }
    }
}

// Never log reqwest's URL: the configured source may contain credentials.
fn transport_failure(error: &reqwest::Error) -> Option<&'static str> {
    if error.is_timeout() {
        Some("timeout")
    } else if error.is_connect() {
        Some("connect")
    } else if error.is_body() || error.is_decode() {
        Some("body")
    } else if error.is_request() && !error.is_redirect() && !error.is_builder() {
        Some("request")
    } else {
        None
    }
}

pub(super) async fn read(
    base: &str,
    settings: &TrackerSettings,
    cat: &str,
    max_topics: i32,
    ct: &CancellationToken,
    metadata: &mut metadata::Batch,
) -> Result<PageOutcome, trackers::Cancelled> {
    trackers::check(ct)?;
    if let Some((_, until)) = RETRY
        .lock()
        .as_ref()
        .filter(|(source, until)| source == base && *until > Utc::now())
    {
        return Ok(PageOutcome::Deferred(*until));
    }
    let url = format!("{base}/{cat}.atom");
    let Some(client) = net::raw_client(&url, settings.useproxy, true) else {
        return Ok(PageOutcome::Unavailable);
    };

    // Retry this forum before advancing the cursor. The caller's hourly
    // deadline covers the entire loop, including rate limiting and backoff.
    let mut delays = [2_000, 10_000].into_iter();
    let bytes = loop {
        trackers::throttle(TRACKER_NAME, settings.parse_delay(), ct).await?;
        trackers::check(ct)?;
        trackers::note_request(TRACKER_NAME);
        let response = tokio::select! {
            biased;
            _ = ct.cancelled() => return Err(trackers::Cancelled),
            response = fetch_once(&client, base, cat) => response,
        };
        match response {
            Ok(FeedResponse::Body(bytes)) => break bytes,
            Ok(FeedResponse::Stop(outcome)) => return Ok(outcome),
            Err(error) => {
                let reason = transport_failure(&error);
                let Some((kind, delay)) = reason.zip(delays.next()) else {
                    parser_log::write(
                        TRACKER_NAME,
                        format!(
                            "Atom forum {cat}: connection failed ({})",
                            reason.unwrap_or("other")
                        ),
                    );
                    return Ok(PageOutcome::Unavailable);
                };
                parser_log::write(
                    TRACKER_NAME,
                    format!("Atom forum {cat}: {kind}, retry in {delay}ms"),
                );
                trackers::sleep(delay, ct).await?;
            }
        }
    };
    let Ok(xml) = std::str::from_utf8(&bytes) else {
        return Ok(PageOutcome::Incomplete);
    };
    let mut list = match parse(xml, cat, &settings.host) {
        Ok(list) => list,
        Err(error) => {
            parser_log::write(TRACKER_NAME, format!("Atom forum {cat}: {error}"));
            return Ok(PageOutcome::Incomplete);
        }
    };
    if max_topics > 0 {
        list.torrents.truncate(max_topics as usize);
    }
    let mut saved = 0;
    for row in list.torrents {
        trackers::check(ct)?;
        let updated = row.createTime;
        let received = row.updateTime;
        let accepted = fdb::upsert_partial_with(row, merge, |stored| {
            // An HTML pause can outlast the first Atom run. Keep recent
            // revisions eligible even when an older size survived the merge.
            if stored.size <= 0.0
                || stored.sid == 0
                || stored.updateTime >= received
                || updated >= received - Duration::days(1)
            {
                metadata.include(cat, updated, stored);
            }
        });
        if accepted.is_some() {
            saved += 1;
        } else {
            list.unreadable += 1;
        }
    }
    parser_log::write(
        TRACKER_NAME,
        format!(
            "Atom forum {cat}: {saved} topics indexed, {} failed",
            list.unreadable
        ),
    );
    Ok(if list.unreadable == 0 {
        PageOutcome::Complete
    } else {
        PageOutcome::Incomplete
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "https://rutracker.org";
    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn entry(title: &str, day: u8, hash: &str) -> String {
        format!(
            r#"<entry><id>tag:rto.feed,2026-11-{day}:/t/42</id>
            <title>{title}</title><updated>2026-11-{day:02}T12:00:00Z</updated>
            <link rel="enclosure" href="magnet:?xt=urn:btih:{hash}&amp;dn=Test"/></entry>"#
        )
    }

    fn xml(entries: &str) -> String {
        format!(r#"<feed xmlns="{ATOM_NS}"><id>tag:rto.feed,2000:/f/842</id>{entries}</feed>"#)
    }

    #[test]
    fn accepts_an_empty_forum_but_rejects_wrong_or_truncated_documents() {
        let empty = xml("");
        assert!(parse(&empty, "842", HOST).unwrap().torrents.is_empty());
        assert!(parse(&empty, "1950", HOST).is_err());
        assert!(parse(&empty.replace(ATOM_NS, "urn:other"), "842", HOST).is_err());
        assert!(parse(&empty.replace("feed>", "html>"), "842", HOST).is_err());
        assert!(parse(empty.trim_end_matches("</feed>"), "842", HOST).is_err());
        assert!(parse("<html>unavailable</html>", "842", HOST).is_err());
    }

    #[test]
    fn documentary_episode_is_indexed_alongside_other_releases() {
        let title =
            "[Обновлено] Наука. Горизонты. 3 сезон: 14 выпуск. Выпуск от 19.12.2026. [2026, HDTV]";
        let episode = entry(title, 18, HASH).replace(":/t/42", ":/t/6955084");
        let other = entry("Дороги [2025, HD]", 17, HASH);
        let feed = xml(&(episode + &other)).replace(":/f/842", ":/f/314");
        let list = parse(&feed, "314", HOST).unwrap();
        assert_eq!(list.unreadable, 0);
        assert_eq!(list.torrents.len(), 2);
        let row = &list.torrents[0];
        assert_eq!(row.url, format!("{HOST}/forum/viewtopic.php?t=6955084"));
        assert_eq!(row.name, "Наука. Горизонты");
        assert_eq!(row.relased, 2026);
        assert_eq!(row.types, ["docuserial", "documovie"]);
        assert_eq!(parser::infohash(&row.magnet).as_deref(), Some(HASH));
    }

    #[test]
    fn keeps_the_newest_topic_revision_and_reports_missing_magnets() {
        let newest = entry("[Обновлено] Сериал / Series [2026, WEB-DL]", 18, HASH);
        let older = entry("Старое / Old [2025, WEB-DL]", 17, &"a".repeat(40));
        let invalid =
            entry("Другое / Other [2026, WEB-DL]", 16, "invalid").replace(":/t/42", ":/t/99");
        let list = parse(&xml(&(newest + &older + &invalid)), "842", HOST).unwrap();
        assert_eq!(list.unreadable, 1);
        assert_eq!(list.torrents.len(), 1);
        let row = &list.torrents[0];
        assert_eq!(row.url, format!("{HOST}/forum/viewtopic.php?t=42"));
        assert_eq!(row.title, "Сериал / Series [2026, WEB-DL]");
        assert_eq!(row.magnet, format!("magnet:?xt=urn:btih:{HASH}&dn=Test"));
    }

    #[test]
    fn accepts_delta_and_http_date_retry_after() {
        let now = DateTime::parse_from_rfc3339("2026-11-18T12:00:00Z")
            .unwrap()
            .to_utc();
        let later = now + Duration::minutes(2);
        assert_eq!(retry_time(Some("120"), now), later);
        assert_eq!(
            retry_time(Some("Wed, 18 Nov 2026 12:02:00 GMT"), now),
            later
        );
    }

    #[test]
    fn atom_rename_preserves_the_numeric_size_without_a_label() {
        let mut row = TorrentDetails {
            magnet: format!("magnet:?xt=urn:btih:{HASH}"),
            ..Default::default()
        };
        let partial = row.clone();
        let mut previous = row.clone();
        previous.size = 10_000_001.0;
        previous.sid = 9;
        merge(&mut row, &previous);
        merge(&mut row, &partial);
        fdb::update_full_details(&mut row);
        assert_eq!((row.size, row.sid), (10_000_001.0, 9));
    }
}
