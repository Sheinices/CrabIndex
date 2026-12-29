// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Kinozal browse page parsing and page classification.
//!
//! Browser-rendered pages (FlareSolverr/Chromium) re-serialize `class='first bg'` / `class=bg`
//! as `class="first bg"` / `class="bg"`, so attribute quotes are optional in every pattern.

use chrono::{DateTime, Duration, Utc};

use crab_core::models::{TaskParse, TorrentDetails};
use crab_core::parsing::tparse;
use crab_core::rx;
use crab_core::{conf, time};

use super::categories::{KinozalCategory, KinozalTitleKind, MAP};
use crate::common::{g, match_row as m, name_before_brackets, nb, parse_int, utc_datetime, year};

const TRACKER_NAME: &str = "kinozal";

const ROW_SPLIT: &str = r#"<tr class=["']?(?:first )?bg["']?>"#;
/// `/details.php` only - `userdetails.php?id=` contains the substring `details.php?id=`.
const TORRENT_LISTING_HREF: &str = r#"href=["']/details\.php\?id=\d+"#;
const NAM_TORRENT_HREF: &str =
    r#"<td class=["']?nam["']?>\s*<a href=["']/details\.php\?id=(\d+)["']"#;
const DETAILS_ID_IN_URL: &str = r"/details\.php\?id=(\d+)";
const HTML_TITLE: &str = r"<title>([^<]+)</title>";
/// Digit immediately before `rel="next"` - 1-based last listing page.
const PAGER_DIGIT_BEFORE_NEXT: &str = r#">([0-9]+)</a></li><li><a rel="next""#;
const BROWSE_SELECT: &str = r#"(?s)<select\s+name=["']?(c|d)["']?[^>]*>(.*?)</select>"#;
const BROWSE_OPTION: &str = r"<option([^>]*)>";
const BROWSE_OPTION_VALUE: &str = r#"value=["']?(\d+)"#;
const ARG_YEAR: &str = r"(?:^|[?&])d=(\d{4})(?:&|$)";

/// Length in UTF-16 code units (what the size thresholds below were tuned against).
fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Browse-list date column (header «Залит»): `сегодня/вчера в HH:mm` or `dd.MM.yyyy в HH:mm`.
/// Kinozal shows «Обновлен» when the torrent was re-uploaded, otherwise the upload date.
/// `None` when unparsable.
pub fn parse_listing_update_time(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let raw = raw.filter(|r| !r.trim().is_empty())?;
    let raw = rx::replace(raw.trim(), "[\n\r\t ]+", " ");

    if let Some(c) = rx::captures_i(&raw, "^(сегодня|вчера) в ([0-9]{2}):([0-9]{2})$")
    {
        let today = time::now().date_naive().and_hms_opt(0, 0, 0)?.and_utc();
        let base = if c.get(1)?.as_str().to_lowercase() == "сегодня" {
            today
        } else {
            today - Duration::days(1)
        };
        let hour: i64 = c.get(2)?.as_str().parse().ok()?;
        let minute: i64 = c.get(3)?.as_str().parse().ok()?;
        return Some(base + Duration::hours(hour) + Duration::minutes(minute));
    }

    let a = rx::groups(
        &raw,
        r"^([0-9]{2})\.([0-9]{2})\.([0-9]{4}) в ([0-9]{2}):([0-9]{2})$",
    );
    if !a[0].is_empty() {
        return utc_datetime(
            a[3].parse().ok()?,
            a[2].parse().ok()?,
            a[1].parse().ok()?,
            a[4].parse().ok()?,
            a[5].parse().ok()?,
        );
    }

    tparse::parse_create_time(&raw, "dd.MM.yyyy")
}

pub fn parse_torrents_from_page(html: &str, cat: &str) -> Vec<TorrentDetails> {
    parse_rows(html, Some(cat))
        .0
        .into_iter()
        .map(|item| item.row)
        .collect()
}

/// Keep the actual section for deferred jobs. Several sections share a
/// media type but use different title parsers.
pub(super) struct ListingRow {
    pub category: &'static str,
    pub row: TorrentDetails,
}

impl AsRef<TorrentDetails> for ListingRow {
    fn as_ref(&self) -> &TorrentDetails {
        &self.row
    }
}

/// The unfiltered browse page mixes movies, series and unsupported sections.
/// Count deliberately skipped links separately from missing category icons.
pub(super) fn parse_rows(html: &str, category: Option<&str>) -> (Vec<ListingRow>, usize) {
    let section = category.and_then(|id| MAP.get_key_value(id));
    if category.is_some() && section.is_none() {
        return (Vec::new(), 0);
    }
    let mut torrents = Vec::new();
    let mut skipped_links = 0;
    let html = tparse::replace_bad_names(html);
    for chunk in rx::split_i(&html, ROW_SPLIT).into_iter().skip(1) {
        // The last split also contains the footer and potentially unrelated links.
        let row = chunk
            .split_once("</tr>")
            .map_or(chunk.as_str(), |(row, _)| row);
        if row.trim().is_empty() {
            continue;
        }
        let (&category, meta) = match section {
            Some(entry) => entry,
            None => {
                let id = m(
                    row,
                    r#"(?i)<img\b[^>]*\bsrc\s*=\s*["']?/pic/cat/(\d+)\.gif\b"#,
                    1,
                );
                let Some(entry) = MAP.get_key_value(id.as_str()) else {
                    if !id.is_empty() {
                        skipped_links += count_torrent_listing_links(Some(row));
                    }
                    continue;
                };
                entry
            }
        };

        let listing_time = m(
            row,
            r#"<td class=["']?sl_p["']?>[0-9]+</td>\s*<td class=["']?s["']?>([^<]+)</td>"#,
            1,
        );
        let Some(create_time) = parse_listing_update_time(Some(&listing_time)) else {
            continue;
        };

        let Some(details_id) = details_id_from_row(row) else {
            continue;
        };

        let title = m(row, r#"class=["']?r[0-9]+["']?>([^<]+)</a>"#, 1);
        let sid = m(row, r#"<td class=["']?sl_s["']?>([0-9]+)</td>"#, 1);
        let pir = m(row, r#"<td class=["']?sl_p["']?>([0-9]+)</td>"#, 1);
        let size_name = m(
            row,
            r#"<td class=["']?s["']?>([0-9\.,]+ (МБ|ГБ|ТБ))</td>"#,
            1,
        );

        if !nb(&title) || !nb(&sid) || !nb(&pir) || !nb(&size_name) {
            continue;
        }

        let url = details_url(&conf().Kinozal.host, details_id);

        let Some(mut t) = from_title(meta, url, &title, row, create_time) else {
            continue;
        };

        t.magnet = crab_core::util::embedded_magnet(row).unwrap_or_default();
        t.sid = parse_int(&sid);
        t.pir = parse_int(&pir);
        t.sizeName = size_name;
        torrents.push(ListingRow { category, row: t });
    }
    (torrents, skipped_links)
}

pub(super) fn from_title(
    meta: &KinozalCategory,
    url: String,
    title: &str,
    context: &str,
    create_time: DateTime<Utc>,
) -> Option<TorrentDetails> {
    let (mut name, originalname, relased) = match meta.title_kind {
        KinozalTitleKind::Movie => parse_movie_title(title),
        KinozalTitleKind::SerialRu => parse_serial_ru_title(title, context),
        KinozalTitleKind::SerialEn => parse_serial_en_title(title, context),
        KinozalTitleKind::TvShow => parse_tv_show_title(title),
    };
    if !nb(&name) {
        name = name_before_brackets(title);
    }
    if !nb(&name) {
        return None;
    }

    let mut row = TorrentDetails::new(TRACKER_NAME, meta.types, url, title.to_owned());
    row.createTime = create_time;
    row.name = name;
    row.originalname = originalname;
    row.relased = relased;
    Some(row)
}

type Names = (String, String, i32);

fn parse_movie_title(title: &str) -> Names {
    // Бэд трип (Приколисты в дороге) / Bad Trip / 2020 / ДБ, СТ / WEB-DLRip (AVC)
    // Интерстеллар / Interstellar (IMAX Edition) / 2014 / ДБ / BDRip
    let x = g(
        title,
        r"^([^\(/]+) (\([^\)/]+\) )?/ ([^\(/]+) (\([^\)/]+\) )?/ ([0-9]{4})",
    );
    if nb(&x[1]) && nb(&x[3]) && nb(&x[5]) {
        return (x[1].clone(), x[3].clone(), year(&x[5]));
    }
    // Name may contain parentheses and season-like slashes (RU-only titles):
    // Голая правда / 2020 / ЛМ / WEB-DLRip
    if let Some(c) = rx::captures(title, r" / ((?:19|20)[0-9]{2}) / ") {
        if let (Some(whole), Some(y)) = (c.get(0), c.get(1)) {
            return (
                title[..whole.start()].trim().to_string(),
                String::new(),
                year(y.as_str()),
            );
        }
    }
    (String::new(), String::new(), 0)
}

fn parse_serial_ru_title(title: &str, row: &str) -> Names {
    if row.contains("сезон") {
        // Сельский детектив (6 сезон: 1-2 серии из 2) / 2020 / РУ / WEB-DLRip (AVC)
        // Фитнес (Королева фитнеса) (1-4 сезон: 1-80 серии из 80) / 2018-2020 / РУ / WEB-DLRip
        let x = g(
            title,
            r"^([^\(/]+) (\([^\)/]+\) )?\([0-9\-]+ сезоны?: [^\)/]+\) ([^/]+ )?/ ([0-9]{4})",
        );
        if nb(&x[1]) && nb(&x[4]) {
            return (x[1].clone(), String::new(), year(&x[4]));
        }
        (String::new(), String::new(), 0)
    } else {
        // Авантюра на двоих (1-8 серии из 8) / 2021 / РУ /  WEBRip (AVC)
        let x = g(
            title,
            r"^([^\(/]+) (\([^\)/]+\) )?\([^\)/]+\) ([^/]+ )?/ ([0-9]{4})",
        );
        (x[1].clone(), String::new(), year(&x[4]))
    }
}

fn parse_serial_en_title(title: &str, row: &str) -> Names {
    if row.contains("сезон") {
        // Сокол и Зимний солдат (1 сезон: 1-2 серия из 6) / The Falcon and the Winter Soldier / 2021 / …
        let x = g(
            title,
            r"^([^\(/]+) (\([^\)/]+\) )?\([0-9\-]+ сезоны?: [^\)/]+\) ([^/]+ )?/ ([^\(/]+) / ([0-9]{4})",
        );
        if nb(&x[1]) && nb(&x[4]) && nb(&x[5]) {
            return (x[1].clone(), x[4].clone(), year(&x[5]));
        }
        (String::new(), String::new(), 0)
    } else {
        // Дикий ангел (151-270 серии из 270) / Muneca Brava / 1998-1999 / ПМ / DVB
        let x = g(
            title,
            r"^([^\(/]+) (\([^\)/]+\) )?\([^\)/]+\) ([^/]+ )?/ ([^\(/]+) / ([0-9]{4})",
        );
        if nb(&x[1]) && nb(&x[4]) && nb(&x[5]) {
            return (x[1].clone(), x[4].clone(), year(&x[5]));
        }
        let x = g(title, r"^([^\(/]+) / ([^\(/]+) / ([0-9]{4})");
        (x[1].clone(), x[2].clone(), year(&x[3]))
    }
}

fn parse_tv_show_title(title: &str) -> Names {
    // Топ Гир (30 сезон: 1-2 выпуски из 10) / Top Gear / 2021 / ЛМ (ColdFilm) / WEBRip
    let x = g(title, r"^([^\(/]+) (\([^\)/]+\) )?/ ([^\(/]+) / ([0-9]{4})");
    if nb(&x[1]) && nb(&x[3]) && nb(&x[4]) {
        return (x[1].clone(), x[3].clone(), year(&x[4]));
    }
    // Супермама (3 сезон: 1-12 выпуски из 40) / 2021 / РУ / IPTV (1080p)
    let x = g(title, r"^([^/\(]+) (\([^\)/]+\) )?/ ([0-9]{4})");
    (x[1].clone(), String::new(), year(&x[3]))
}

/// AJAX fragments may be UTF-8 even when browse.php uses Windows-1251.
/// Only undo a lossless round trip. Leave actual Windows-1251 text alone.
fn details_text(body: &str) -> std::borrow::Cow<'_, str> {
    if !body.is_ascii() {
        let (bytes, _, errors) = crab_core::net::cp1251().encode(body);
        if !errors {
            if let Ok(utf8) = String::from_utf8(bytes.into_owned()) {
                return utf8.into();
            }
        }
    }
    body.into()
}

fn visible_text(html: &str) -> String {
    crab_core::util::html_decode(&rx::replace(html, r"<[^>]*>", " "))
}

fn without_scripts(html: &str) -> String {
    rx::replace_i(
        html,
        r"(?s)<!--.*?-->|<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>",
        " ",
    )
}

/// Do not use an arbitrary 40-character token from an error page or script.
pub fn parse_info_hash(html: Option<&str>) -> Option<String> {
    let html = html.filter(|h| !h.trim().is_empty())?;
    if len16(html) > 8000
        || html.contains("t_peer")
        || is_login_wall(Some(html))
        || is_transient_browse_failure(Some(html))
    {
        return None;
    }
    let fragment = without_scripts(&details_text(html));
    let text = visible_text(&fragment);
    if explicit_error(&text).is_some() {
        return None;
    }
    let raw = text.trim();
    let mut candidates = Vec::new();
    if raw.len() == 40 && raw.bytes().all(|c| c.is_ascii_hexdigit()) {
        candidates.push(raw.to_owned());
    }
    let labels = rx::all_groups_i(
        &text,
        r"\b(?:инфо[\s_-]*х[еэ]ш|info[\s_-]*hash)(?:\s*[:=：]\s*|\s+)([a-f0-9]{40})\b",
    );
    let attributes = rx::all_groups_i(
        &fragment,
        r#"<[a-z][^>]*\sdata-info-?hash\s*=\s*["']([a-f0-9]{40})["']"#,
    );
    for fields in labels.into_iter().chain(attributes) {
        candidates.push(fields[1].clone());
    }
    for link in rx::all_groups_i(&fragment, r#"magnet:\?[^"'<>\s]+"#) {
        if let Some(magnet) = crab_core::util::embedded_magnet(&link[0]) {
            candidates.push(crab_core::util::magnet_infohash(&magnet)?);
        }
    }
    let first = candidates.first()?;
    candidates
        .iter()
        .all(|hash| hash.eq_ignore_ascii_case(first))
        .then(|| first.clone())
}

fn is_release_download(base: &url::Url, href: &str, id: i32) -> bool {
    let Ok(link) = base.join(&crab_core::util::html_decode(href)) else {
        return false;
    };
    if id <= 0
        || link.path() != "/download.php"
        || !link.username().is_empty()
        || link.password().is_some()
        || link.scheme() != base.scheme()
        || link.port() != base.port()
    {
        return false;
    }
    let Some(host) = base.host_str() else {
        return false;
    };
    if link.host_str() != Some(host)
        && link.host_str().and_then(|s| s.strip_prefix("dl.")) != Some(host)
    {
        return false;
    }
    let mut ids = link
        .query_pairs()
        .filter(|(name, _)| name.eq_ignore_ascii_case("id"));
    let Some((_, value)) = ids.next() else {
        return false;
    };
    ids.next().is_none() && value == id.to_string()
}

/// The page can contain recommendations and comments. Only accept a hash on
/// this release's own download control or its immediately adjacent magnet.
pub(super) fn release_hash(html: &str, host: &str, id: i32) -> Result<String, &'static str> {
    let clean = without_scripts(html);
    if !is_logged_in(&clean) {
        return Err("no-login-marker");
    }
    if clean.contains("t_peer") {
        return Err("listing");
    }
    let canonical = rx::group_i(
        &clean,
        r#"<link\b(?=[^>]*\srel\s*=\s*["']canonical["'])[^>]*\shref\s*=\s*["']([^"']+)["']"#,
        1,
    );
    if !canonical.is_empty() && try_get_details_id(&canonical) != Some(id) {
        return Err("wrong-release");
    }
    let base = url::Url::parse(host).map_err(|_| "invalid-host")?;
    let controls = rx::all_groups_i(
        &clean,
        r#"(?s)<a\b[^>]*\shref\s*=\s*["']([^"']*download\.php\?[^"']+)["'][^>]*>.*?</a>(?:\s*<a\b[^>]*\shref\s*=\s*["']magnet:\?[^"']+["'][^>]*>)?"#,
    );
    let mut candidates = Vec::new();
    for control in controls {
        if is_release_download(&base, &control[1], id) {
            // The download URL itself may contain unrelated query parameters.
            candidates.push(control[0].replacen(&control[1], "", 1));
        }
    }
    if candidates.is_empty() {
        return Err("no-matching-download");
    }
    parse_info_hash(Some(&candidates.join(" "))).ok_or("no-unique-hash")
}

fn daily_limit_in_text(text: &str) -> Option<u32> {
    let limit = rx::group_i(
        text,
        r"\bвам\s+доступно\s+к\s+[^0-9\r\n]{1,60}([0-9]{1,6})\s+раздач(?:а|и|у)?\s+в\s+сутки\b",
        1,
    );
    limit.parse().ok()
}

pub(super) fn daily_limit(html: &str) -> Option<u32> {
    let text = visible_text(&without_scripts(&details_text(html)));
    daily_limit_in_text(&text)
}

fn explicit_error(text: &str) -> Option<&'static str> {
    // A refusal or a quota page can also invite visitors to sign in.
    // That invitation alone must never trigger a new password submission.
    if daily_limit_in_text(text).is_some() {
        Some("daily-limit")
    } else if rx::is_match_i(
        text,
        concat!(
            r"доступ (?:закрыт|ограничен|запрещ[её]н)|нет (?:доступа|прав)|недостаточно прав|",
            r"превышен лимит|лимит (?:скачиваний|запросов)|слишком много запросов|",
            r"access denied|too many requests|forbidden",
        ),
    ) {
        Some("refused")
    } else if rx::is_match_i(
        text,
        r"only ajax requests|ajax request required|только ajax[\s-]*запрос",
    ) {
        Some("ajax-required")
    } else if rx::is_match_i(
        text,
        r"(?:торрент[\s-]*файл|раздача|торрент)\s+(?:не найдена?|удал[её]на?)",
    ) {
        Some("not-found")
    } else if rx::is_match_i(
        text,
        concat!(
            r"авторизуйтесь|войдите на сайт|не авторизованы|необходимо войти|",
            r"требуется авторизация|только для зарегистрированных|login required|please log in",
        ),
    ) {
        Some("login")
    } else {
        None
    }
}

/// Only fixed labels are safe in logs, including when a response contains
/// private account information, cookies or download links.
pub(super) fn hash_failure_kind(html: &str) -> &'static str {
    let text = visible_text(&without_scripts(&details_text(html)));
    if let Some(error) = explicit_error(&text) {
        error
    } else if text.contains('\u{fffd}') {
        "encoding"
    } else if text.trim().is_empty() {
        "empty-markup"
    } else if rx::is_match_i(&text, r"\b[a-f0-9]{40}\b") {
        "unlabelled-hash"
    } else {
        "unknown"
    }
}

/// Never include upstream text, attribute values, URLs or tokens in cron output.
pub(super) fn hash_reply_shape(html: &str) -> String {
    let decoded = details_text(html);
    let clean = without_scripts(&decoded);
    let text = visible_text(&clean);
    let shape = if rx::is_match_i(&clean, r"<form\b") {
        "form"
    } else if rx::is_match_i(&clean, r"<(?:ul|li|ol)\b") {
        "list"
    } else if rx::is_match_i(&clean, r"<[a-z]\w*\b") {
        "html"
    } else if clean.trim_start().starts_with(['{', '[']) {
        "json-like"
    } else {
        "text"
    };
    let mut markers = Vec::new();
    for (pattern, marker) in [
        (r"ошибк|error|неверн|invalid", "error"),
        (r"ajax|xmlhttprequest", "ajax"),
        (r"referer|referrer", "referer"),
        (r"авторизац|регистрац|вход|войти|login|account", "account"),
        (r"сесси|session|cookie", "session"),
        (r"запрос|request", "request"),
        (r"лимит|огранич|limit|превыш", "limit"),
        (r"скача|загруз|download", "download"),
        (r"х[еэ]ш|hash|btih", "hash"),
        (r"магнет|magnet", "magnet"),
        (r"торрент|раздач|torrent", "torrent"),
    ] {
        if rx::is_match_i(&text, pattern) {
            markers.push(marker);
        }
    }
    if markers.is_empty() {
        markers.push("none");
    }
    format!(
        "shape={shape} visible={} markers={}",
        text.trim().chars().count(),
        markers.join(",")
    )
}

pub fn is_logged_in(html: &str) -> bool {
    !html.is_empty() && html.contains(">Выход</a>")
}

/// Missing body, nginx 503 behind Cloudflare, or a CF interstitial - retry, do not log in again.
pub fn is_transient_browse_failure(html: Option<&str>) -> bool {
    let Some(html) = html.filter(|h| !h.trim().is_empty()) else {
        return true;
    };
    let lower = html.to_lowercase();
    if lower.contains("just a moment") || lower.contains("один момент") {
        return true;
    }
    len16(html) < 2000 && lower.contains("503 service temporarily unavailable")
}

pub fn is_login_wall(html: Option<&str>) -> bool {
    let Some(h) = html.filter(|h| !h.trim().is_empty()) else {
        return false;
    };
    if is_transient_browse_failure(html) || is_logged_in(h) {
        return false;
    }
    let lower = h.to_lowercase();
    lower.contains("takelogin.php")
        || lower.contains("take_login")
        || rx::is_match(&lower, r#"\bname\s*=\s*["']?username\b"#)
}

/// Torrent id from a details URL; `None` for `userdetails.php` profile links.
pub fn try_get_details_id(url: &str) -> Option<i32> {
    if url.is_empty() || url.to_lowercase().contains("userdetails") {
        return None;
    }
    rx::captures_i(url, DETAILS_ID_IN_URL)?
        .get(1)?
        .as_str()
        .parse::<i32>()
        .ok()
        .filter(|id| *id > 0)
}

pub fn details_url(host: &str, id: i32) -> String {
    let base = if host.trim().is_empty() {
        "https://kinozal.guru"
    } else {
        host.trim_end_matches('/')
    };
    format!("{base}/details.php?id={id}")
}

fn details_id_from_row(row: &str) -> Option<i32> {
    if let Some(id) = rx::captures_i(row, NAM_TORRENT_HREF)
        .and_then(|c| c.get(1)?.as_str().parse::<i32>().ok())
        .filter(|id| *id > 0)
    {
        return Some(id);
    }
    let href = rx::group_i(row, TORRENT_LISTING_HREF, 0);
    if href.is_empty() {
        return None;
    }
    try_get_details_id(&href)
}

pub fn count_torrent_listing_links(html: Option<&str>) -> usize {
    match html {
        Some(h) if !h.is_empty() => rx::re_i(TORRENT_LISTING_HREF)
            .find_iter(h)
            .filter(|m| m.is_ok())
            .count(),
        _ => 0,
    }
}

pub fn has_torrent_listing_links(html: Option<&str>) -> bool {
    count_torrent_listing_links(html) > 0
}

fn has_kinozal_title(html: &str) -> bool {
    if html.is_empty() {
        return false;
    }
    let t = rx::group_i(html, HTML_TITLE, 1);
    if !t.is_empty() && t.to_lowercase().contains("кинозал") {
        return true;
    }
    html.contains("Кинозал.GURU") || html.contains("Кинозал.ТВ")
}

/// Real browse table (header present). Rows are not required - empty categories are valid.
pub fn is_valid_browse_page(html: Option<&str>) -> bool {
    matches!(html, Some(h) if !h.trim().is_empty() && h.contains("t_peer") && has_kinozal_title(h))
}

/// Year filter past the last listing: logged-in chrome, no table, «Нет активных раздач».
/// («уточните параметры поиска» also appears on listings over 5000 hits, so it is not used.)
pub fn is_empty_search_result(html: Option<&str>) -> bool {
    if is_transient_browse_failure(html) || is_login_wall(html) {
        return false;
    }
    let Some(h) = html else { return false };
    if h.contains("t_peer") {
        return false;
    }
    if !is_logged_in(h) || !has_kinozal_title(h) {
        return false;
    }
    h.contains("Нет активных раздач")
}

/// Selected option value of browse `select name=c|d`; `None` without such a form.
pub fn try_get_selected_browse_filter(html: &str, name: &str) -> Option<String> {
    if html.is_empty() || name.is_empty() {
        return None;
    }
    for select in rx::all_groups_i(html, BROWSE_SELECT) {
        if !select[1].eq_ignore_ascii_case(name) {
            continue;
        }
        for option in rx::all_groups_i(&select[2], BROWSE_OPTION) {
            let attrs = &option[1];
            if !attrs.to_lowercase().contains("selected") {
                continue;
            }
            let v = rx::group_i(attrs, BROWSE_OPTION_VALUE, 1);
            return (!v.is_empty()).then_some(v);
        }
    }
    None
}

pub fn try_get_requested_year(arg: Option<&str>) -> Option<String> {
    let arg = arg.filter(|a| !a.is_empty())?;
    let y = rx::group_i(arg, ARG_YEAR, 1);
    (!y.is_empty()).then_some(y)
}

/// Leftover browser tab: listing/empty HTML for another category or year. Without form
/// fields it is not a mismatch; selected year 0 (all years) is not a mismatch either.
/// A recent mixed listing must be unfiltered. Regular hourly categories
/// (`arg == None`) only require a matching category.
pub fn browse_filters_mismatch(html: Option<&str>, cat: &str, arg: Option<&str>) -> bool {
    let Some(html) = html.filter(|h| !h.trim().is_empty()) else {
        return false;
    };
    if cat.trim().is_empty() {
        return false;
    }
    if let Some(selected_cat) = try_get_selected_browse_filter(html, "c") {
        if selected_cat != cat {
            return true;
        }
    }
    if cat == super::ALL_CATEGORIES && arg.is_none() {
        return try_get_selected_browse_filter(html, "d").is_some_and(|year| year != "0");
    }
    if let Some(year) = try_get_requested_year(arg) {
        if let Some(selected_year) = try_get_selected_browse_filter(html, "d") {
            if selected_year != "0" && selected_year != year {
                return true;
            }
        }
    }
    false
}

/// The digit before `rel="next"` is the 1-based last listing page, URL `page` is 0-based:
/// pages `0..count`. No pager → one page.
pub fn year_task_page_count_digit(pager_digit_before_next: i32) -> i32 {
    if pager_digit_before_next <= 0 {
        1
    } else {
        pager_digit_before_next
    }
}

pub fn year_task_page_count(html: &str) -> i32 {
    if html.trim().is_empty() {
        return 1;
    }
    match rx::group_i(html, PAGER_DIGIT_BEFORE_NEXT, 1).parse::<i32>() {
        Ok(d) => year_task_page_count_digit(d),
        Err(_) => 1,
    }
}

/// Drop URL pages at or past the page count (old inclusive tails).
pub fn prune_pages_beyond_year_count(tasks: &mut Vec<TaskParse>, page_count: i32) -> i32 {
    if tasks.is_empty() {
        return 0;
    }
    let page_count = page_count.max(1);
    let before = tasks.len();
    tasks.retain(|t| t.page < page_count);
    (before - tasks.len()) as i32
}

/// Length / t_peer / title for stale-page logs (no cookies, no body).
pub fn format_browse_diag(html: Option<&str>) -> String {
    let Some(html) = html.filter(|h| !h.is_empty()) else {
        return "len=0".into();
    };
    let t: String = rx::group_i(html, HTML_TITLE, 1)
        .trim()
        .chars()
        .take(80)
        .collect();
    format!(
        "len={} t_peer={} title={t}",
        len16(html),
        if html.contains("t_peer") {
            "True"
        } else {
            "False"
        }
    )
}

/// UpdateTasksParse year-page delay, capped so 25 cats × ~37 years finish inside the wall clock.
pub fn update_tasks_parse_delay_ms(parse_delay: i32) -> i32 {
    parse_delay.clamp(0, 2000)
}

/// Logged-in chrome without a `t_peer` table (typical ~15 KB empty browser tab): retry,
/// do not log in again and do not mark the page done. Empty search is not stale.
pub fn is_stale_listing_html(html: Option<&str>) -> bool {
    if is_transient_browse_failure(html) || is_login_wall(html) || is_empty_search_result(html) {
        return false;
    }
    let Some(h) = html else { return false };
    if h.contains("t_peer") {
        return false;
    }
    is_logged_in(h)
}

/// Empty listing (no torrent hrefs) → done. Parser miss (hrefs but 0 rows) → not done.
/// Rows still needing a magnet → not done until every row is resolved.
pub fn should_mark_page_done(
    parsed_count: usize,
    resolved_count: usize,
    listing_href_count: usize,
) -> bool {
    if listing_href_count > 0 && parsed_count == 0 {
        return false;
    }
    if parsed_count == 0 {
        return true;
    }
    resolved_count >= parsed_count
}

/// Kinozal re-hashes the .torrent when episodes/voices are added while the listing title
/// often stays the same, so the hash is re-fetched unless title, size and date are unchanged.
pub fn should_skip_hash_fetch(cached: &TorrentDetails, parsed: &TorrentDetails) -> bool {
    if crab_core::util::magnet_infohash(&cached.magnet).is_none() {
        return false;
    }
    if cached.title != parsed.title || cached.sizeName != parsed.sizeName {
        return false;
    }
    parsed.createTime <= cached.createTime
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_listing_recognizes_each_supported_category_by_its_row_icon() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kinozal");
        for (cat, meta) in MAP.iter() {
            let html =
                std::fs::read_to_string(fixtures.join(format!("browse_c{cat}.html"))).unwrap();
            let (rows, skipped) = parse_rows(&html, None);
            assert_eq!(skipped, 0, "cat={cat}");
            assert!(rows.len() >= 40, "cat={cat}, parsed={}", rows.len());
            for item in rows {
                assert_eq!(item.category, *cat);
                assert_eq!(item.row.types, meta.types, "cat={cat}");
            }
        }
    }

    #[test]
    fn unsupported_sections_do_not_hide_missing_icons() {
        let unsupported =
            r#"<tr class="bg"><img src="/pic/cat/999.gif"><a href="/details.php?id=1"></a></tr>"#;
        let missing = r#"<tr class="bg"><a href="/details.php?id=2"></a></tr>"#;
        let (rows, skipped) = parse_rows(unsupported, None);
        assert!(rows.is_empty());
        assert_eq!(skipped, count_torrent_listing_links(Some(unsupported)));
        let mixed = format!("{unsupported}{missing}");
        let (rows, skipped) = parse_rows(&mixed, None);
        assert!(rows.is_empty());
        assert_eq!(skipped, 1);
        assert_eq!(count_torrent_listing_links(Some(&mixed)), 2);
    }

    #[test]
    fn a_year_filtered_tab_is_not_a_recent_mixed_listing() {
        let selected = r#"<select name="d"><option value="2022" selected>2022</option></select>"#;
        assert!(browse_filters_mismatch(Some(selected), "0", None));
        assert!(!browse_filters_mismatch(Some(selected), "8", None));
        let all = selected.replace("2022", "0");
        assert!(!browse_filters_mismatch(Some(&all), "0", None));
    }

    #[test]
    fn account_quota_takes_precedence_over_hashes_and_handles_markup() {
        let body = "Вам доступно к просмотру лишь <b>100</b> раздач в сутки.";
        assert_eq!(daily_limit(body), Some(100));
        assert_eq!(hash_failure_kind(body), "daily-limit");
        assert!(parse_info_hash(Some(&format!("{body} Инфо хеш: {HASH}"))).is_none());
        assert_eq!(
            daily_limit("Вам доступно к просмотру 0 раздач в сутки"),
            Some(0)
        );
        assert_eq!(daily_limit(&format!("<script>{body}</script>")), None);
        assert_eq!(daily_limit("Всего 100 раздач в сутки"), None);
        assert_eq!(daily_limit("Вам доступно к просмотру 100 файлов"), None);
    }

    const HASH: &str = "0123456789ABCDEF0123456789ABCDEF01234567";

    #[test]
    fn hash_fragment_handles_mixed_encodings_and_rejects_unrelated_tokens() {
        let body = format!("<li>Инфо хеш <b>{HASH}</b></li>");
        let decoded = crab_core::net::cp1251().decode(body.as_bytes()).0;
        assert_eq!(parse_info_hash(Some(&decoded)).as_deref(), Some(HASH));
        let field = format!(r#"<span data-info-hash="{HASH}"></span>"#);
        assert_eq!(parse_info_hash(Some(&field)).as_deref(), Some(HASH));

        for body in [
            format!("<script>var label = 'Инфо хеш: {HASH}'</script>"),
            format!("<!-- info hash: {HASH} -->"),
            format!("<li>Session: {HASH}</li>"),
            format!("Info hash: {HASH} Info hash: {}", "0".repeat(40)),
            format!("Info hash: {HASH} magnet:?xt=urn:btih:{}", "0".repeat(40)),
            format!("Доступ запрещён <li>Инфо хеш: {HASH}</li>"),
            format!("<input name='username'>Info hash: {HASH}"),
        ] {
            assert_eq!(parse_info_hash(Some(&body)), None);
        }
    }

    #[test]
    fn details_hash_must_match_the_release_and_be_logged_in() {
        let html = format!(
            r#"<a>Выход</a>
            <a href="/download.php?id=41230">download</a>
            <a href="magnet:?xt=urn:btih:{HASH}&amp;tr=private">magnet</a>
            <a href="/download.php?id=42">download</a>
            <p>comments</p><a href="magnet:?xt=urn:btih:{HASH}">comment</a>"#
        );
        let host = "https://kinozal.test";
        assert_eq!(
            release_hash(&html, host, 41230),
            Ok(HASH.to_ascii_lowercase())
        );
        assert!(release_hash(&html, host, 4123).is_err());
        assert!(release_hash(&html, host, 42).is_err());
        assert!(release_hash(&html.replace("Выход", "Вход"), host, 41230).is_err());
    }

    #[test]
    fn absolute_download_links_are_scoped_to_the_source_and_exact_id() {
        let host = "https://kinozal.test";
        let card =
            |href: &str| format!(r#"<a>Выход</a><a data-infohash="{HASH}" href="{href}">file</a>"#);
        for href in [
            "https://dl.kinozal.test/download.php?type=1&amp;id=42",
            "//kinozal.test/download.php?id=42&amp;passkey=private",
            "./download.php?id=42",
        ] {
            assert_eq!(release_hash(&card(href), host, 42).as_deref(), Ok(HASH));
        }
        for href in [
            "https://unrelated.test/download.php?id=42",
            "https://dl.kinozal.test.evil.test/download.php?id=42",
            "https://user@kinozal.test/download.php?id=42",
            "https://kinozal.test:1999/download.php?id=42",
            "/download.php?id=42&amp;id=43",
            "/download.php?id=420",
            "/download.php?url=download.php?id=42",
        ] {
            assert!(release_hash(&card(href), host, 42).is_err(), "{href}");
        }
        let card = card("/download.php?id=42");
        let unrelated = format!(r#"<link rel="canonical" href="/details.php?id=43">{card}"#);
        assert_eq!(release_hash(&unrelated, host, 42), Err("wrong-release"));
        let conflicting = card.clone() + &card.replace(HASH, &"0".repeat(40));
        assert!(release_hash(&conflicting, host, 42).is_err());
    }

    #[test]
    fn diagnostics_use_fixed_markers_only() {
        let html = r#"<li data-user="private">Ошибка запроса. Cookie secret=abcdef</li>
            <script>login(account)</script>"#;
        let diag = hash_reply_shape(html);
        assert!(diag.contains("shape=list"));
        assert!(diag.contains("markers=error,session,request"));
        for private in ["private", "secret", "abcdef", "Ошибка", "account"] {
            assert!(!diag.contains(private));
        }
        assert_eq!(
            hash_failure_kind("Only AJAX requests are supported"),
            "ajax-required"
        );
        assert_eq!(hash_failure_kind("Лимит скачиваний исчерпан"), "refused");
    }

    #[test]
    fn refusal_and_missing_file_are_distinct_from_unknown_markup() {
        assert_eq!(hash_failure_kind("Торрент файл не найден."), "not-found");
        assert_eq!(hash_failure_kind("Доступ запрещён"), "refused");
        assert_eq!(hash_failure_kind("<b>Авторизуйтесь</b>"), "login");
        assert_eq!(hash_failure_kind("private account details"), "unknown");
    }
}
