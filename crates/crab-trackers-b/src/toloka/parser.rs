// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Toloka forum listing parser (`/f{cat}` pages).

use chrono::{DateTime, Utc};
use crab_core::models::{TaskParse, TorrentDetails};
use crab_core::parsing::tparse;
use crab_core::{conf, rx, time, util};
use once_cell::sync::Lazy;
use regex::Regex;

use crate::common;

const TRACKER_NAME: &str = "toloka";
static NAVIGATION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?is)<span\b[^>]*class=["']navigation["'][^>]*>(.*?)</span>"#).unwrap()
});
static LINKS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?is)<a\b[^>]*href=["']([^"']+)["'][^>]*>\s*([^<]+?)\s*</a>"#).unwrap()
});

/// Listing row plus the `download.php?id=` value used to fetch the .torrent.
#[derive(Clone, Debug, Default)]
pub struct TolokaDetails {
    pub t: TorrentDetails,
    pub download_id: String,
}

impl AsRef<TorrentDetails> for TolokaDetails {
    fn as_ref(&self) -> &TorrentDetails {
        &self.t
    }
}

impl AsMut<TorrentDetails> for TolokaDetails {
    fn as_mut(&mut self) -> &mut TorrentDetails {
        &mut self.t
    }
}

/// Number of pages and the offset between consecutive pages in this forum.
#[derive(Clone, Copy)]
pub(super) struct Pager {
    pub pages: i32,
    pub step: i64,
}

/// First-page navigation gives both the last page and the account's actual offset step.
pub(super) fn first_page_pager(html: &str, category: Option<&str>) -> Option<Pager> {
    if !looks_like_forum_listing(html) {
        return None;
    }
    let mut pages = 1;
    let mut step = None;
    let mut numbered_page = false;
    for nav in NAVIGATION.captures_iter(html) {
        let links: Vec<_> = LINKS.captures_iter(&nav[1]).collect();
        if links.len() != nav[1].matches("</a>").count() {
            return None;
        }
        for link in links {
            let label = link[2].trim();
            let page = match label.parse::<i32>() {
                Ok(n) if n > 1 => {
                    numbered_page = true;
                    n
                }
                _ if label == "наступна" => 2,
                _ => return None,
            };
            let href = &link[1];
            let path = href.split(['?', '#']).next()?.rsplit('/').next()?;
            let (cat, offset) = path.strip_prefix('f')?.split_once('-')?;
            if !cat.bytes().all(|b| b.is_ascii_digit()) || category.is_some_and(|id| id != cat) {
                return None;
            }
            let offset = offset.parse::<i64>().ok()?;
            let index = i64::from(page - 1);
            if offset <= 0 || offset % index != 0 {
                return None;
            }
            let stride = offset / index;
            if step.is_some_and(|s| s != stride) {
                return None;
            }
            step = Some(stride);
            pages = pages.max(page);
        }
    }
    // A "next" link alone does not establish the size of the archive.
    if (step.is_some() && !numbered_page)
        || (step.is_none()
            && (!html.contains("class=\"forumline\"")
                || rx::is_match_i(html, r#"href\s*=\s*["'](?:[^"'?#]*/)?f[0-9]+-[0-9]+"#)))
    {
        return None;
    }
    Some(Pager {
        pages,
        step: step.unwrap_or(0),
    })
}

pub fn last_page_from_html(html: &str) -> i32 {
    first_page_pager(html, None).map_or(0, |p| p.pages)
}

pub(super) fn is_login_form(html: &str) -> bool {
    rx::is_match_i(
        html,
        r#"<input\b[^>]*\b(?:type|name)\s*=\s*["']password["']"#,
    )
}

pub fn looks_like_forum_listing(html: &str) -> bool {
    html.contains("</table>")
        && html.contains("</html>")
        && !is_login_form(html)
        && (html.contains("class=\"topictitle\"")
            || (html.contains("class=\"forumline\"") && html.contains("class=\"topicsort\"")))
}

/// Drop map slots at or past the live page count (exclusive `page < page_count`).
pub fn prune_pages_beyond_page_count(tasks: Option<&mut Vec<TaskParse>>, page_count: i32) -> i32 {
    common::prune_pages_beyond_page_count(tasks, page_count)
}

#[derive(Default)]
pub(super) struct Listing {
    pub torrents: Vec<TolokaDetails>,
    pub unreadable: usize,
}

pub fn parse_torrents_from_page(html: &str, cat: &str) -> Vec<TolokaDetails> {
    parse_listing(html, cat).torrents
}

pub(super) fn parse_listing(html: &str, cat: &str) -> Listing {
    let mut listing = Listing::default();
    let Some(types) = get_types_for_category(cat) else {
        return listing;
    };
    let html = tparse::replace_bad_names(html);
    for row in html.split("</tr>") {
        let has_torrent = row.contains("download.php")
            || row.contains("class=\"seedmed\"")
            || row.contains("class=\"leechmed\"");
        if !has_torrent || rx::is_match_i(row, "Збір коштів") {
            continue;
        }
        let Some(create_time) = try_parse_create_time(row) else {
            listing.unreadable += 1;
            continue;
        };
        let Some((url, title, sid, pir, size_name)) = try_parse_row_fields(row) else {
            listing.unreadable += 1;
            continue;
        };

        let (name, originalname, relased) = parse_title_names(cat, &title);
        let mut name = name.unwrap_or_default();
        if util::is_blank(&name) {
            name = common::first_title_segment(&title);
        }
        if util::is_blank(&name) {
            listing.unreadable += 1;
            continue;
        }

        let download_id = rx::group_i(
            row,
            r#"href="(?:https?://[^"/]+)?/?download\.php\?id=([0-9]+)""#,
            1,
        );
        if util::is_blank(&download_id) {
            listing.unreadable += 1;
            continue;
        }

        let mut t = TorrentDetails::new(TRACKER_NAME, types, url, title);
        t.sid = common::parse_int(&sid);
        t.pir = common::parse_int(&pir);
        t.sizeName = size_name;
        t.createTime = create_time;
        t.name = name;
        t.originalname = originalname.unwrap_or_default();
        t.relased = relased;
        listing.torrents.push(TolokaDetails { t, download_id });
    }
    listing
}

fn match_row(row: &str, pattern: &str) -> String {
    let res = util::html_decode(rx::group_i(row, pattern, 1).trim()).replace('\u{00A0}', " ");
    rx::replace(&res, "[\n\r\t ]+", " ").trim().to_string()
}

fn try_parse_create_time(row: &str) -> Option<DateTime<Utc>> {
    let raw = match_row(
        row,
        r#"class="postdetails">([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2})"#,
    )
    .replace('-', ".");
    let dt = common::parse_ymd_hm(&raw)?;
    if time::is_min(&dt) {
        return None;
    }
    Some(dt)
}

fn try_parse_row_fields(row: &str) -> Option<(String, String, String, String, String)> {
    let url = match_row(
        row,
        r#"<a href="(?:https?://[^"/]+)?/?(t[0-9]+)" class="topictitle""#,
    );
    let title = match_row(row, r#"class="topictitle">([^<]+)</a>"#);
    let sid = match_row(row, r#"<span class="seedmed"[^>]*><b>([0-9]+)</b></span>"#);
    let pir = match_row(row, r#"<span class="leechmed"[^>]*><b>([0-9]+)</b></span>"#);
    let size_name = match_row(
        row,
        r#"<a href="(?:https?://[^"/]+)?/?download\.php[^"]+"[^>]*>([^<]+)</a>"#,
    )
    .replace("&nbsp;", " ")
    .replace('\u{a0}', " ");

    if [&url, &title, &sid, &pir, &size_name]
        .iter()
        .any(|s| util::is_blank(s))
        || size_name == "0 B"
        || size_name
            .to_lowercase()
            .contains(&"Завантажити".to_lowercase())
    {
        return None;
    }
    let url = format!("{}/{url}", conf().Toloka.host.trim_end_matches('/'));
    Some((url, title, sid, pir, size_name))
}

type Names = (Option<String>, Option<String>, i32);

fn parse_title_names(cat: &str, title: &str) -> Names {
    match cat {
        "16" | "96" | "19" | "139" | "12" | "131" | "84" | "42" | "140" => parse_movie_title(title),
        "32" | "173" | "174" | "44" | "230" | "226" | "227" | "228" | "229" | "127" | "124"
        | "125" | "132" => parse_serial_title(title),
        _ => (None, None, 0),
    }
}

/// (pattern, name group, original group (0 = none), year group, trim name)
type Layout = (&'static str, usize, usize, usize, bool);

fn first_layout(title: &str, layouts: &[Layout]) -> Names {
    for (p, n, o, y, trim) in layouts {
        let g = rx::groups(title, p);
        let get = |i: usize| g.get(i).cloned().unwrap_or_default();
        let (name, orig, year) = (
            get(*n),
            if *o > 0 { get(*o) } else { String::new() },
            get(*y),
        );
        if !util::is_blank(&name) && (*o == 0 || !util::is_blank(&orig)) && !util::is_blank(&year) {
            let name = if *trim { name.trim().to_string() } else { name };
            let orig = if *o > 0 {
                Some(orig.trim().to_string())
            } else {
                None
            };
            return (Some(name), orig, year.parse().unwrap_or(0));
        }
    }
    (None, None, 0)
}

fn parse_movie_title(title: &str) -> Names {
    first_layout(
        title,
        &[
            (
                r"^([^/\(\[]+)/[^/\(\[]+/([^/\(\[]+) \(([0-9]{4})(\)|-)",
                1,
                2,
                3,
                true,
            ),
            (
                r"^([^/\(\[]+)/([^/\(\[]+) \(([0-9]{4})(\)|-)",
                1,
                2,
                3,
                true,
            ),
            (
                r"^([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)",
                1,
                0,
                2,
                false,
            ),
            (r"^([^/\(\[]+) \(([0-9]{4})(\)|-)", 1, 0, 2, false),
        ],
    )
}

fn parse_serial_title(title: &str) -> Names {
    first_layout(
        title,
        &[
            (
                r"^([^/\(\[]+) \([^\)]+\) \([^\)]+\) ?/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)",
                1,
                2,
                3,
                true,
            ),
            (
                r"^([^/\(\[]+) \([^\)]+\) ?/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)",
                1,
                2,
                3,
                true,
            ),
            (
                r"^([^/\(\[]+) (\(|\[)[^\)\]]+(\)|\]) ?/([^/\(\[]+) \(([0-9]{4})(\)|-)",
                1,
                4,
                5,
                true,
            ),
            (
                r"^([^/\(\[]+)/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)",
                1,
                2,
                3,
                true,
            ),
            (
                r"^([^/\(\[]+)/[^/\(\[]+/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)",
                1,
                2,
                3,
                true,
            ),
            (r"^([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)", 1, 0, 2, true),
        ],
    )
}

pub fn get_types_for_category(cat: &str) -> Option<&'static [&'static str]> {
    Some(match cat {
        "16" | "96" | "42" => &["movie"],
        "19" | "139" | "84" => &["multfilm"],
        "32" | "173" | "124" => &["serial"],
        "174" | "44" | "125" => &["multserial"],
        "226" | "227" | "228" | "229" | "230" | "12" | "131" | "140" => {
            &["docuserial", "documovie"]
        }
        "127" => &["anime"],
        "132" => &["tvshow"],
        _ => return None,
    })
}
