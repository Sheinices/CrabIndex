// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! The public feed lists releases, but does not supply their magnets.

use anyhow::{ensure, Context};
use chrono::{DateTime, Utc};
use crab_core::config::TrackerSettings;
use crab_core::models::TorrentDetails;
use crab_core::net::{cf, http};
use crab_core::parsing::tparse;
use crab_core::trackers;
use indexmap::IndexMap;
use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::{Position, Url};

use super::super::{categories, parser, source, ALTERNATE_HOST, TRACKER_NAME};

pub fn endpoint(settings: &TrackerSettings) -> anyhow::Result<Option<Url>> {
    let custom = settings.feedUrl.as_deref().map(str::trim);
    if custom == Some("") {
        return Ok(None);
    }
    let host = Url::parse(&settings.host).context("invalid Kinozal.host")?;
    let known_site =
        host.host_str() == Some("kinozal.guru") || &host[..Position::BeforePath] == ALTERNATE_HOST;
    let feed = match custom {
        Some(url) => Url::parse(url).context("invalid Kinozal.feedUrl")?,
        None if known_site => host.join("/rss.xml")?,
        None => return Ok(None),
    };
    ensure!(
        matches!(feed.scheme(), "http" | "https")
            && feed.origin() == host.origin()
            && feed.username().is_empty()
            && feed.password().is_none()
            && feed.fragment().is_none(),
        "Kinozal.feedUrl must be a public URL on the same origin as Kinozal.host"
    );
    Ok(Some(feed))
}

#[derive(Deserialize)]
enum Document {
    #[serde(rename = "rss")]
    Rss { channel: Channel },
}

#[derive(Deserialize)]
struct Channel {
    #[serde(rename = "item", default)]
    items: Vec<Item>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    title: String,
    category: String,
    link: String,
    guid: String,
    #[serde(rename = "pubDate")]
    published: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Release {
    pub category: String,
    pub title: String,
    pub published: DateTime<Utc>,
}

impl Release {
    pub fn valid(&self) -> bool {
        categories::MAP.contains_key(self.category.as_str())
            && !self.title.trim().is_empty()
            && self.title.len() <= 4096
    }

    pub fn row(&self, host: &str, id: i32) -> Option<TorrentDetails> {
        let category = categories::MAP.get(self.category.as_str())?;
        parser::from_title(
            category,
            parser::details_url(host, id),
            &self.title,
            &self.title,
            self.published,
        )
    }
}

#[derive(Default)]
pub(super) struct Listing {
    pub releases: IndexMap<i32, Release>,
    pub skipped: usize,
    pub invalid: usize,
}

// Never visit a URL from the feed, even if it looks like a release link.
fn release_id(feed: &Url, link: &str) -> Option<i32> {
    let url = Url::parse(link.trim()).ok()?;
    // The alternate site's RSS publishes kinozal.me permalinks. Only take
    // their numeric ID. Requests and stored links still use the selected site.
    let alternate_permalink = &feed[..Position::BeforePath] == ALTERNATE_HOST
        && feed.path() == "/rss.xml"
        && &url[..Position::BeforePath] == "https://kinozal.me";
    if (url.origin() != feed.origin() && !alternate_permalink)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.path() != "/details.php"
    {
        return None;
    }
    let id = url.query()?.strip_prefix("id=")?;
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok().filter(|n| *n > 0)
}

fn parse_item(feed: &Url, item: Item) -> Option<(i32, Release)> {
    let id = release_id(feed, &item.link)?;
    if !item.guid.trim().is_empty() && release_id(feed, &item.guid) != Some(id) {
        return None;
    }
    let release = Release {
        title: tparse::replace_bad_names(item.title.trim()),
        category: item.category.trim().to_owned(),
        published: DateTime::parse_from_rfc2822(item.published.trim())
            .ok()?
            .to_utc(),
    };
    release.valid().then_some((id, release))
}

pub(super) fn parse(feed: &Url, bytes: &[u8]) -> anyhow::Result<Listing> {
    let xml = std::str::from_utf8(bytes).context("RSS is not UTF-8")?;
    let Document::Rss { channel } =
        quick_xml::de::from_str(xml).map_err(|_| anyhow::anyhow!("invalid RSS document"))?;
    ensure!(!channel.items.is_empty(), "empty RSS channel");
    let mut listing = Listing::default();
    for item in channel.items {
        let category = item.category.trim();
        if !category.is_empty()
            && category.bytes().all(|b| b.is_ascii_digit())
            && !categories::MAP.contains_key(category)
        {
            listing.skipped += 1;
            continue;
        }
        let Some((id, release)) = parse_item(feed, item) else {
            listing.invalid += 1;
            continue;
        };
        if listing
            .releases
            .get(&id)
            .is_none_or(|old| release.published > old.published)
        {
            listing.releases.insert(id, release);
        }
    }
    ensure!(
        !listing.releases.is_empty() || listing.invalid == 0,
        "no readable RSS items"
    );
    Ok(listing)
}

// A missing feed can use the regular HTML parser. A refusal must stop the run.
pub(super) enum Response {
    Missing,
    Invalid(String),
    Ready(Listing),
}

pub(super) async fn fetch(
    settings: &TrackerSettings,
    feed: &Url,
    ct: &CancellationToken,
) -> anyhow::Result<Response> {
    trackers::throttle(TRACKER_NAME, settings.parse_delay(), ct).await?;
    trackers::check(ct)?;
    super::check_settings(settings)?;
    ensure!(!source::site_paused(feed.as_str()), "source paused");
    let client = http::raw_client(feed.as_str(), settings.useproxy, false)
        .context("RSS client unavailable")?;
    trackers::note_request(TRACKER_NAME);
    let response = client
        .get(feed.clone())
        .header(ACCEPT, "application/rss+xml, application/xml, text/xml")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("RSS request failed"))?;
    let status = response.status().as_u16();
    if let Some(reason) = source::note_limit(feed.as_str(), status, response.headers()) {
        anyhow::bail!(reason);
    }
    if matches!(status, 404 | 410) {
        return Ok(Response::Missing);
    }
    ensure!(status == 200, "RSS HTTP {status}");
    let bytes = http::try_read_body(response, 1_000_000)
        .await
        .map_err(|_| anyhow::anyhow!("RSS body read failed"))?
        .context("RSS response too large")?;
    match parse(feed, &bytes) {
        Ok(listing) => Ok(Response::Ready(listing)),
        Err(error) => {
            // A truncated XML response can still leave older jobs eligible.
            // Never follow a login page or an interstitial with more requests.
            let text = std::str::from_utf8(&bytes).unwrap_or_default();
            ensure!(
                text.contains("<rss")
                    && !cf::is_challenge_body(text)
                    && !parser::is_login_wall(Some(text)),
                "RSS access refused or unexpected response"
            );
            Ok(Response::Invalid(error.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "https://kinozal.guru";
    const DATE: &str = "Sat, 26 Dec 2026 11:29:30 +0300";

    fn item(id: i32, cat: &str, title: &str, date: &str) -> String {
        let link = format!("{HOST}/details.php?id={id}");
        format!(
            "<item><title>{title}</title><link>{link}</link><category>{cat}</category>
            <guid isPermaLink=\"true\">{link}</guid><pubDate>{date}</pubDate></item>"
        )
    }

    fn listing(items: &str) -> anyhow::Result<Listing> {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rss version=\"2.0\">
            <channel><title>Кинозал</title>{items}</channel></rss>"
        );
        parse(&Url::parse(HOST)?, xml.as_bytes())
    }

    #[test]
    fn known_sites_enable_rss_automatically_and_custom_urls_are_public() {
        let mut settings = TrackerSettings::default();
        for host in [HOST, ALTERNATE_HOST] {
            settings.host = format!("{host}/");
            assert_eq!(
                endpoint(&settings).unwrap().unwrap().as_str(),
                format!("{host}/rss.xml")
            );
        }
        settings.feedUrl = Some(" ".into());
        assert!(endpoint(&settings).unwrap().is_none());
        settings.host = "https://mirror.test".into();
        settings.feedUrl = None;
        assert!(endpoint(&settings).unwrap().is_none());
        settings.feedUrl = Some("https://mirror.test/latest.xml".into());
        assert!(endpoint(&settings).unwrap().is_some());
        for url in [
            "https://anywhere.test/rss.xml",
            "https://user:pass@mirror.test/rss.xml",
            "http://mirror.test/rss.xml",
            "https://mirror.test:81/rss.xml",
            "file:///tmp/rss.xml",
            "bogus",
        ] {
            settings.feedUrl = Some(url.into());
            assert!(endpoint(&settings).is_err(), "{url}");
        }
    }

    #[test]
    fn alternate_feed_uses_only_the_id_from_canonical_permalinks() {
        let feed = Url::parse(&format!("{ALTERNATE_HOST}/rss.xml")).unwrap();
        let entry =
            item(2168208, "8", "Кино / 2026 / HD", DATE).replace(HOST, "https://kinozal.me");
        let xml = format!("<rss><channel>{entry}</channel></rss>");
        let listing = parse(&feed, xml.as_bytes()).unwrap();
        let row = listing.releases[&2168208]
            .row(ALTERNATE_HOST, 2168208)
            .unwrap();
        assert_eq!(row.url, format!("{ALTERNATE_HOST}/details.php?id=2168208"));

        let link = "https://kinozal.me/details.php?id=2168208";
        for other in [
            "https://kinozal.guru/rss.xml",
            "https://other.test/rss.xml",
            "http://kinozal.jumpingcrab.com/rss.xml",
            "https://kinozal.jumpingcrab.com:8443/rss.xml",
            "https://kinozal.jumpingcrab.com/other.xml",
        ] {
            assert!(
                release_id(&Url::parse(other).unwrap(), link).is_none(),
                "{other}"
            );
        }
        for invalid in [
            "http://kinozal.me/details.php?id=2168208",
            "https://kinozal.me:8443/details.php?id=2168208",
            "https://kinozal.me.example.org/details.php?id=2168208",
            "https://user@kinozal.me/details.php?id=2168208",
            "https://kinozal.me/details.php?id=2168208&other=1",
            "https://kinozal.me/userdetails.php?id=2168208",
        ] {
            assert!(release_id(&feed, invalid).is_none(), "{invalid}");
        }
        let conflict = xml.replacen("2168208", "2168209", 1);
        assert!(parse(&feed, conflict.as_bytes()).is_err());
    }

    #[test]
    fn reads_real_feed_fields_reuses_title_rules_and_keeps_only_the_latest_revision() {
        let items = [
            item(42, "8", "Один &amp; два / One and Two / 2026 / HD", DATE),
            item(
                43,
                "46",
                "<![CDATA[Путь (1 сезон: 1-3 серии из 6) / Way / 2026 / HD]]>",
                DATE,
            ),
            item(
                42,
                "8",
                "Предыдущая версия",
                "Fri, 25 Dec 2026 09:00:00 GMT",
            ),
            item(44, "48", "Вне категорий", DATE),
            item(45, "8", "Сломанная дата", "invalid"),
            item(46, "8", "", DATE),
        ];
        let feed = listing(&items.concat()).unwrap();
        assert_eq!((feed.releases.len(), feed.skipped, feed.invalid), (2, 1, 2));
        let movie = feed.releases[&42].row(HOST, 42).unwrap();
        assert_eq!(movie.types, ["movie"]);
        assert_eq!(movie.url, format!("{HOST}/details.php?id=42"));
        assert_eq!(movie.name, "Один & два");
        assert_eq!(movie.originalname, "One and Two");
        assert_eq!(movie.relased, 2026);
        assert!(movie.magnet.is_empty() && movie.sizeName.is_empty());
        assert_eq!(movie.createTime.to_rfc3339(), "2026-12-26T08:29:30+00:00");
        let series = feed.releases[&43].row(HOST, 43).unwrap();
        assert_eq!(series.types, ["serial"]);
        assert_eq!(series.name, "Путь");
        assert_eq!(series.originalname, "Way");
    }

    #[test]
    fn rejects_wrong_site_profile_conflicting_ids_and_non_rss_documents() {
        let feed = Url::parse(HOST).unwrap();
        for link in [
            "https://kinozal.guru/userdetails.php?id=42",
            "https://kinozal.guru.evil.test/details.php?id=42",
            "https://x@kinozal.guru/details.php?id=42",
            "https://kinozal.guru/details.php?id=42&id=5",
            "https://kinozal.guru/details.php?id=0",
            "https://kinozal.guru/details.php?id=99999999999999",
            "https://kinozal.guru/details.php?id=1#fragment",
            "/details.php?id=1",
        ] {
            assert!(release_id(&feed, link).is_none(), "{link}");
        }
        let conflict = item(42, "8", "Конфликт", DATE).replacen("id=42", "id=43", 1);
        assert!(listing(&conflict).is_err());
        assert!(listing("").is_err());
        assert!(listing("<item>").is_err());
        for bad in ["<html>Just a moment</html>", "<feed/>", "<rss/>", ""] {
            assert!(parse(&feed, bad.as_bytes()).is_err());
        }
    }
}
