// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Rutracker HTML parsing: forum listing rows, pager, topic page magnet.

use chrono::{DateTime, Utc};
use crab_core::models::{TaskParse, TorrentDetails};
use crab_core::parsing::{rutracker_title, tparse};
use crab_core::{conf, rx, time, util};
use once_cell::sync::Lazy;
use regex::Regex;

use super::categories::{self, TitleKind};
use crate::common;

const TRACKER_NAME: &str = "rutracker";
const PAGE_OF_RE: &str = r"Страница <b>1</b> из <b>([0-9]+)</b>";
static TOPIC_START: Lazy<Regex> = Lazy::new(|| {
    // Some listings have extra classes on the wrapping div. The title link also
    // has a torTopic class, so don't split on its class list.
    Regex::new(
        r#"(?im)(?:<div\b[^>]*\bclass\s*=\s*["'][^"']*\btorTopic\b[^"']*["'][^>]*>|^\s*class\s*=\s*["']torTopic["'])"#,
    )
    .unwrap()
});

/// 1-based page count from «Страница 1 из N». Task slots are 0..N-1 (`start=page*50`).
pub fn last_page_from_html(html: &str) -> i32 {
    if util::is_blank(html) {
        return 0;
    }
    let g = rx::group(html, PAGE_OF_RE, 1);
    match g.parse::<i32>() {
        Ok(n) if n >= 1 => n,
        _ => 0,
    }
}

/// Real viewforum HTML (topics or pager), not a Cloudflare interstitial / empty fetch.
pub fn looks_like_forum_listing(html: &str) -> bool {
    if util::is_blank(html) {
        return false;
    }
    TOPIC_START.is_match(html) || rx::is_match(html, PAGE_OF_RE)
}

pub fn topic_row_count(html: &str) -> i32 {
    if util::is_blank(html) {
        return 0;
    }
    TOPIC_START.find_iter(html).count() as i32
}

/// Live page count for UpdateTasksParse. 0 = failed fetch (do not prune).
/// Emptied archives still advertise «из 475» with zero rows - treated as 1 page.
pub fn effective_page_count(html: &str) -> i32 {
    if !looks_like_forum_listing(html) {
        return 0;
    }
    if topic_row_count(html) == 0 {
        return 1;
    }
    last_page_from_html(html).max(1)
}

/// Drop map slots at or past the live page count (exclusive `page < page_count`).
pub fn prune_pages_beyond_page_count(tasks: Option<&mut Vec<TaskParse>>, page_count: i32) -> i32 {
    common::prune_pages_beyond_page_count(tasks, page_count)
}

pub fn parse_torrents_from_page(html: &str, cat: &str) -> Vec<TorrentDetails> {
    parse_listing(html, cat)
        .map(|list| list.torrents.into_iter().map(|row| row.torrent).collect())
        .unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Listing<T = TorrentDetails> {
    pub torrents: Vec<T>,
    /// Old posts that still have a torrent status icon but an explicitly empty cell.
    pub empty_torrents: usize,
    pub unreadable: usize,
    pub first_issue: Option<String>,
}

/// An absent counter is different from an explicit zero. Sparse archive
/// listings must not wipe counters obtained from a previous complete page.
#[derive(Default)]
pub(super) struct ListedTopic {
    pub torrent: TorrentDetails,
    pub seeders: Option<i32>,
    pub leechers: Option<i32>,
}

impl AsRef<TorrentDetails> for ListedTopic {
    fn as_ref(&self) -> &TorrentDetails {
        &self.torrent
    }
}

impl ListedTopic {
    pub fn restore_missing_fields(&mut self, cached: &TorrentDetails) {
        self.torrent.sid = self.seeders.unwrap_or(cached.sid);
        self.torrent.pir = self.leechers.unwrap_or(cached.pir);
    }
}

/// An empty forum or intentionally filtered title is valid. Unreadable rows
/// keep the archive page pending while its readable topics can still be saved.
pub(super) fn parse_listing(html: &str, cat: &str) -> Option<Listing<ListedTopic>> {
    let meta = categories::get(cat)?;
    if !looks_like_forum_listing(html) {
        return None;
    }
    let mut listing = Listing::default();
    let html = tparse::replace_bad_names(html);
    for (number, chunk) in TOPIC_START.split(&html).enumerate().skip(1) {
        let row = chunk.split_once("</tr>").map_or(chunk, |(row, _)| row);
        let Some((url, title)) = topic_link(row) else {
            listing.unreadable += 1;
            listing
                .first_issue
                .get_or_insert_with(|| format!("row {number} has no valid topic ID or title"));
            continue;
        };
        if has_empty_torrent_cell(row) {
            if row.contains("tor-icon") {
                listing.empty_torrents += 1;
            }
            continue;
        }
        let size = listing_size(row);
        if size.is_empty()
            && !row.contains("dl-stub")
            && !row.contains("dl.php?t=")
            && !row.contains("tor-icon")
        {
            listing.unreadable += 1;
            listing.first_issue.get_or_insert_with(|| {
                let id = url.rsplit_once("?t=").map_or("?", |(_, id)| id);
                format!("row {number}, topic {id} has no recognizable torrent fields")
            });
            continue;
        }
        let Some(mut torrent) = torrent_from_title(meta, url, title) else {
            continue;
        };
        let seeders = counter(row, "seedmed");
        let leechers = counter(row, "leechmed");
        torrent.sid = seeders.unwrap_or_default();
        torrent.pir = leechers.unwrap_or_default();
        torrent.sizeName = size;
        torrent.createTime = try_parse_create_time(row).unwrap_or_else(time::min);
        listing.torrents.push(ListedTopic {
            torrent,
            seeders,
            leechers,
        });
    }
    Some(listing)
}

/// Both discussions and old posts can have an empty download column. Even
/// tor-approved can outlive the file. A missing or damaged cell proves nothing.
fn has_empty_torrent_cell(row: &str) -> bool {
    rx::is_match_i(
        row,
        r#"<td\b[^>]*\sclass\s*=\s*["'](?:[^"']*\s)?vf-col-tor(?:\s[^"']*)?["'][^>]*>(?:\s|&nbsp;|&#160;|<br\s*/?>)*</td>"#,
    ) && !rx::is_match_i(
        row,
        r"\b(?:dl-stub|seedmed|leechmed|magnet-link|tor-hash|tor-size)\b|dl\.php\?|magnet:\?",
    )
}

pub(super) fn torrent_from_title(
    meta: &categories::Category,
    url: String,
    title: String,
) -> Option<TorrentDetails> {
    let (name, originalname, relased, skip_row) = parse_title_names(meta.title_kind, &title);
    if skip_row {
        return None;
    }
    let mut name = name.unwrap_or_default();
    if util::is_blank(&name) {
        name = common::first_title_segment(&title);
    }
    if util::is_blank(&name) {
        return None;
    }
    let mut t = TorrentDetails::new(TRACKER_NAME, meta.types, url, title);
    t.name = name;
    t.originalname = originalname.unwrap_or_default();
    t.relased = relased;
    Some(t)
}

pub(super) fn topic_url(host: &str, id: &str) -> String {
    format!("{}/forum/viewtopic.php?t={id}", host.trim_end_matches('/'))
}

/// Fill createTime/magnet from the topic page. True when a magnet was found.
pub fn apply_topic_page_details(t: &mut TorrentDetails, full_news: Option<&str>) -> bool {
    full_news.is_some_and(|html| read_topic_details(t, html).is_ok())
}

fn topic_hash(html: &str, url: &str) -> Result<String, &'static str> {
    let canonical = rx::group_i(
        html,
        r#"<link\b(?=[^>]*\srel\s*=\s*["']canonical["'])[^>]*\shref\s*=\s*["']([^"']+)["']"#,
        1,
    );
    let expected = url.rsplit_once("?t=").map(|(_, id)| id);
    let mut verified = false;
    if let Some(expected) = expected.filter(|_| !canonical.is_empty()) {
        let link = util::html_decode(&canonical);
        let id = rx::group_i(&link, r"(?:^|/)viewtopic\.php\?t=(\d+)(?:[&#]|$)", 1);
        if id != expected {
            return Err("canonical URL does not match topic");
        }
        verified = true;
    }
    let magnet = util::html_decode(&rx::group_i(
        html,
        r#"<a\b(?=[^>]*\sclass\s*=\s*["'][^"']*\bmagnet-link\b[^"']*["'])[^>]*\shref\s*=\s*["'](magnet:[^"']+)["']"#,
        1,
    ));
    // The hash field is useful only if the page identifies the exact requested topic.
    let mut hash = String::new();
    if verified {
        for field in rx::all_groups_i(
            html,
            r#"<span\b[^>]*\sid\s*=\s*["']tor-hash["'][^>]*>\s*([a-f0-9]{40})\s*</span>"#,
        ) {
            if !hash.is_empty() && !hash.eq_ignore_ascii_case(&field[1]) {
                return Err("conflicting topic hashes");
            }
            hash.clone_from(&field[1]);
        }
    }
    if !magnet.is_empty() {
        let token = infohash(&magnet).ok_or("invalid magnet")?;
        if !hash.is_empty() && !hash.eq_ignore_ascii_case(&token) {
            return Err("conflicting topic hashes");
        }
        return Ok(magnet);
    }
    if !hash.is_empty() {
        return Ok(format!("magnet:?xt=urn:btih:{}", hash.to_ascii_lowercase()));
    }
    if rx::is_match_i(
        html,
        r"нет прав для (?:чтения|просмотра)|доступ к (?:этой )?теме (?:закрыт|ограничен)|необходимо авторизоваться",
    ) {
        return Err("topic access restricted");
    }
    if rx::is_match_i(
        html,
        r"тема (?:не найдена|не существует|удалена)|такой темы не существует",
    ) {
        return Err("topic reported unavailable");
    }
    Err("HTTP 200 without a topic magnet")
}

pub(super) fn read_topic_details(t: &mut TorrentDetails, html: &str) -> Result<(), &'static str> {
    let clean = rx::replace_i(
        html,
        r"(?s)<!--.*?-->|<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>",
        " ",
    );
    let full_news = clean.as_str();
    let magnet = topic_hash(full_news, &t.url)?;
    let posted = rx::group_i(
        full_news,
        r#"<a\b[^>]*\bclass=["'][^"']*\bp-link\b[^"']*["'][^>]*>([^<]+)</a>"#,
        1,
    );
    let posted = cell_text(&posted);
    // Chrono's %Y also accepts two digits, interpreting 12-12-26 as year 12.
    let date = if rx::is_match(&posted, r"^\d{4}[-./]") {
        common::parse_ymd_hm(&posted)
    } else {
        tparse::parse_exact(&posted, "dd-MM-yy HH:mm")
            .or_else(|| tparse::parse_create_time(&posted.replace('-', " "), "dd.MM.yy HH:mm"))
    };
    if let Some(ct) = date.filter(|d| !time::is_min(d)) {
        t.createTime = ct;
    }
    if t.sizeName.is_empty() {
        let size = rx::group_i(
            full_news,
            r#"(?:\btor-size\b[^>]*>|(?:Размер|Size):\s*(?:</?[^>]+>\s*)*)([\d.,]+(?:\s|&nbsp;)*(?:[GMT]B|[МГТ]Б))\b"#,
            1,
        );
        t.sizeName = cell_text(&size);
    }
    t.magnet = magnet;
    Ok(())
}

pub(super) fn infohash(magnet: &str) -> Option<String> {
    let url = url::Url::parse(magnet).ok()?;
    if url.scheme() != "magnet" {
        return None;
    }
    url.query_pairs()
        .filter(|(name, _)| name == "xt")
        .find_map(|(_, xt)| {
            let (prefix, token) = xt.rsplit_once(':')?;
            if !prefix.eq_ignore_ascii_case("urn:btih")
                || !matches!(token.len(), 32 | 40)
                || !token.bytes().all(|c| c.is_ascii_alphanumeric())
            {
                return None;
            }
            util::magnet_infohash(&xt)
        })
}

/// Skip the topic GET when listing title and size match a row that already has a magnet
/// written at or after the listing timestamp. A title-only check froze magnets when the
/// torrent was replaced in-place.
pub fn should_skip_topic_fetch(cached: Option<&TorrentDetails>, listing: &TorrentDetails) -> bool {
    let Some(cached) = cached else { return false };
    if infohash(&cached.magnet).is_none() {
        return false;
    }
    if cached.title != listing.title {
        return false;
    }
    if listing.sizeName.is_empty() || !size_names_equal(&cached.sizeName, &listing.sizeName) {
        return false;
    }
    if time::is_min(&listing.createTime) || time::is_min(&cached.updateTime) {
        return false;
    }
    listing.createTime <= cached.updateTime
}

fn size_names_equal(left: &str, right: &str) -> bool {
    normalize_size_name(left).to_lowercase() == normalize_size_name(right).to_lowercase()
}

fn normalize_size_name(size_name: &str) -> String {
    if util::is_blank(size_name) {
        return String::new();
    }
    let decoded = util::html_decode(size_name).replace('\u{00a0}', " ");
    rx::replace(decoded.trim(), r"\s+", " ")
}

fn cell_text(raw: &str) -> String {
    let text = rx::replace(raw, "<[^>]+>", "");
    let decoded = util::html_decode(&text);
    rx::replace(decoded.trim(), r"\s+", " ")
}

fn try_parse_create_time(row: &str) -> Option<DateTime<Utc>> {
    let date = rx::group_i(
        row,
        r#"<p\b[^>]*>\s*(?:<[^>]+>\s*)*([0-9]{4}[-.][0-9]{2}[-.][0-9]{2}(?:\s|&nbsp;)+[0-9]{2}:[0-9]{2})(?::[0-9]{2})?\s*<"#,
        1,
    );
    common::parse_ymd_hm(&cell_text(&date)).filter(|d| !time::is_min(d))
}

fn topic_link(row: &str) -> Option<(String, String)> {
    // Restrict fallback links to the title block. A last-post link can point
    // at a different post and must never become the torrent identity.
    let title_block = row.split_once("</div>").map_or(row, |(title, _)| title);
    let captures = rx::captures_i(
        title_block,
        r#"(?s)<a\b[^>]*\bid\s*=\s*["']tt-([0-9]+)["'][^>]*>(.*?)</a>"#,
    )
    .or_else(|| {
        rx::captures_i(
            title_block,
            r#"(?s)<a\b[^>]*\bhref\s*=\s*["'](?:[^"']*/)?viewtopic\.php\?t=(\d+)(?:[&#][^"']*)?["'][^>]*>(.*?)</a>"#,
        )
    })?;
    let id = captures.get(1)?.as_str();
    let title = cell_text(captures.get(2)?.as_str());
    if title.is_empty() || id.parse::<i32>().ok()? <= 0 {
        return None;
    }
    Some((topic_url(&conf().Rutracker.host, id), title))
}

fn counter(row: &str, class: &str) -> Option<i32> {
    let pattern = format!(
        r#"(?s)<span\b[^>]*\bclass\s*=\s*["'][^"']*\b{class}\b[^"']*["'][^>]*>(.*?)</span>"#
    );
    let value = cell_text(&rx::group_i(row, &pattern, 1));
    value.replace(' ', "").parse().ok().filter(|n| *n >= 0)
}

fn listing_size(row: &str) -> String {
    let raw = rx::group_i(
        row,
        r#"(?s)<a\b[^>]*(?:\bdl-stub\b|\bdl\.php\?t=\d+)[^>]*>(.*?)</a>"#,
        1,
    );
    let size = cell_text(&raw);
    if crab_core::fdb::size_from_name(&size) > 0 {
        size
    } else {
        String::new()
    }
}

type Names = (Option<String>, Option<String>, i32, bool);

/// `(name, originalname, relased, skip_row)` from the topic title; see [`rutracker_title`].
fn parse_title_names(kind: TitleKind, title: &str) -> Names {
    let k = match kind {
        TitleKind::Movie => rutracker_title::Kind::Movie,
        TitleKind::Serial => rutracker_title::Kind::Serial,
        TitleKind::NonStandard => rutracker_title::Kind::NonStandard,
    };
    rutracker_title::parse(k, title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discussions_do_not_keep_an_archive_page_pending() {
        let html = include_str!("../../tests/fixtures/Rutracker/forum_24.html");
        let list = parse_listing(html, "24").unwrap();
        assert_eq!(topic_row_count(html), 50);
        assert_eq!(list.unreadable, 0);
        assert!(!list.torrents.is_empty());
    }

    #[test]
    fn archived_posts_can_keep_a_status_icon_after_the_torrent_is_gone() {
        let mut html = String::new();
        for id in 1..=50 {
            let status = if id == 50 { "doubtful" } else { "approved" };
            html.push_str(&format!(
                r#"<tr><td><div class="torTopic">
                    <span class="tor-icon tor-{status}">√</span>
                    <a id="tt-{id}" href="viewtopic.php?t={id}">Match {id} [2015, HDTV]</a>
                    <span class="t-icon-attach"></span>
                    </div></td><td class="vf-col-tor tCenter med nowrap">
                    </td><td class="vf-col-last-post"><p>2015-11-02 13:45</p></td></tr>"#
            ));
        }

        assert_eq!(topic_row_count(&html), 50);
        let list = parse_listing(&html, "1998").unwrap();
        assert_eq!(list.unreadable, 0);
        assert_eq!(list.empty_torrents, 50);
        assert!(list.torrents.is_empty());
    }

    #[test]
    fn sparse_or_damaged_torrent_fields_still_need_a_topic_read() {
        let title = r#"<tr><td><div class="torTopic"><span class="tor-icon tor-approved">√</span>
            <a id="tt-42" href="viewtopic.php?t=42">Final [2026, HDTV]</a></div></td>"#;
        let empty = r#"<td class="vf-col-tor">&nbsp;</td>"#;
        for fields in [
            String::new(),
            r#"<td class="vf-col-tor">?"#.to_owned(),
            r#"<td class="vf-col-tor">?</td>"#.to_owned(),
            format!(r#"{empty}<a class="dl-stub">?</a>"#),
            format!(r#"{empty}<a href="dl.php?t=42">Download</a>"#),
            format!(r#"{empty}<span class="seedmed"><b>0</b></span>"#),
            format!(r#"{empty}<span class="leechmed"><b>0</b></span>"#),
            format!(r#"{empty}<a class="magnet-link">Magnet</a>"#),
        ] {
            let html = format!("{title}{fields}</tr>");
            let list = parse_listing(&html, "751").unwrap();
            assert_eq!(list.torrents.len(), 1, "{fields}");
            assert_eq!(list.unreadable, 0);
        }
    }

    #[test]
    fn all_saved_forum_pages_can_finish_without_unrecognized_rows() {
        for cat in ["1950", "842", "1105", "1392", "709", "24"] {
            let path = format!(
                "{}/tests/fixtures/Rutracker/forum_{cat}.html",
                env!("CARGO_MANIFEST_DIR")
            );
            let html = std::fs::read_to_string(path).unwrap();
            let list = parse_listing(&html, cat).unwrap();
            assert_eq!(list.unreadable, 0, "forum {cat}: {:?}", list.first_issue);
        }
    }

    #[test]
    fn a_damaged_torrent_is_still_pending_even_next_to_a_discussion() {
        let html = r#"<tr><div class="torTopic"><a id="tt-1">Topic</a></div>
            <td class="vf-col-tor">?</td></tr>
            <tr><div class="torTopic"><a id="tt-2">Rules</a></div>
            <td class="vf-col-tor">&nbsp;</td></tr>"#;
        let list = parse_listing(html, "24").unwrap();
        assert_eq!(list.unreadable, 1);
        assert_eq!(
            list.first_issue.as_deref(),
            Some("row 1, topic 1 has no recognizable torrent fields")
        );
    }

    #[test]
    fn archive_handles_multiline_titles_sparse_counters_and_closed_topics() {
        let html = r#"<tr>
            <div class='extra torTopic'><a class='torTopic' href='viewtopic.php?t=321'>
                Match <wbr>day
                1 / Replay [2026, HDTV]
            </a></div>
            <td class='vf-col-tor'>
                <span title='Seeders' class='seedmed small'><b>0</b></span>
                <a href='dl.php?t=321'><b>1.5</b>&nbsp;GB</a>
            </td>
            <p class='small'><span>2026-12-12&nbsp;22:30:01</span></p>
            </tr><tr>
            <div class="torTopic"><span class="tor-icon tor-closed"></span>
            <a id="tt-322">Closed discussion</a></div>
            <td class="vf-col-tor">&nbsp;</td></tr>"#;
        let list = parse_listing(html, "343").unwrap();
        assert_eq!(topic_row_count(html), 2);
        assert_eq!(list.unreadable, 0);
        assert_eq!(list.torrents.len(), 1);
        let mut row = list.torrents.into_iter().next().unwrap();
        let cached = TorrentDetails {
            sid: 23,
            pir: 6,
            ..Default::default()
        };
        row.restore_missing_fields(&cached);
        let t = row.torrent;
        assert!(t.url.ends_with("?t=321"));
        assert_eq!(t.title, "Match day 1 / Replay [2026, HDTV]");
        assert_eq!(t.sizeName, "1.5 GB");
        assert_eq!((t.sid, t.pir), (0, 6));
        assert_eq!(t.createTime.to_rfc3339(), "2026-12-12T22:30:00+00:00");
    }

    #[test]
    fn topic_details_can_recover_an_incomplete_listing_without_inventing_a_date() {
        let html = r#"<div class="torTopic"><a id="tt-23">Match / Replay</a></div>
            <span class="tor-icon tor-approved"></span><a class="dl-stub">?</a>"#;
        let list = parse_listing(html, "259").unwrap();
        let mut t = list.torrents.into_iter().next().unwrap().torrent;
        assert!(time::is_min(&t.createTime));
        let details = r#"<a href="viewtopic.php?t=23" class="p-link small">12-12-26 22:30</a>
            <span class="tor-size">12.4&nbsp;GB</span>
            <a class="magnet-link" href="magnet:?xt=urn:btih:00112233445566778899aabbccddeeff00112233">Link</a>"#;
        assert!(apply_topic_page_details(&mut t, Some(details)));
        assert_eq!(t.createTime.to_rfc3339(), "2026-12-12T22:30:00+00:00");
        assert_eq!(t.sizeName, "12.4 GB");
    }

    #[test]
    fn damaged_title_cannot_match_the_link_in_the_last_post_column() {
        let html = r#"<div class="torTopic">Missing link</div>
            <a class="dl-stub">1 GB</a><a href="viewtopic.php?t=123">Last post</a>"#;
        let list = parse_listing(html, "259").unwrap();
        assert_eq!(list.unreadable, 1);
        assert_eq!(
            list.first_issue.as_deref(),
            Some("row 1 has no valid topic ID or title")
        );
        assert!(list.torrents.is_empty());
    }
}
