// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Application configuration: strongly typed mirror of `init.yaml` / `init.conf`
//! (models, loader and hot reload).
//!
//! Field names match the YAML keys (`conf().Rutor.host`, `conf().evercache.enable`).
//!
//! Loading "populates" the defaults: the user document is deep-merged
//! over the defaults (objects merge key-by-key, case-insensitively; scalars/arrays
//! replace; `null` keeps the default), and string scalars are coerced to the
//! numeric/bool type of the default where needed (YAML → JSON quirk of the original).

use arc_swap::ArcSwapOption;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LoginSettings {
    pub u: Option<String>,
    pub p: Option<String>,
}

/// Where the health card sends its signals (see `crabindex::health`). Empty fields = off.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NotifyOptions {
    pub enable: bool,
    /// Telegram bot token (`123456:ABC...`), from @BotFather.
    pub telegramToken: String,
    /// Chat or channel id the bot writes to.
    pub telegramChatId: String,
    /// POST JSON `{host, at, new, resolved, active}` to this URL.
    pub webhookUrl: String,
    /// Do not repeat a message about the same signal more often than this (minutes).
    pub cooldownMinutes: i32,
}

impl Default for NotifyOptions {
    fn default() -> Self {
        NotifyOptions {
            enable: true,
            telegramToken: String::new(),
            telegramChatId: String::new(),
            webhookUrl: String::new(),
            cooldownMinutes: 360,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerSettings {
    pub host: String,
    pub alias: Option<String>,
    /// RuTracker Atom directory or Kinozal RSS URL. An empty override selects HTML.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedUrl: Option<String>,
    pub cookie: Option<String>,
    /// When true and logParsers is enabled, parser writes to Data/log/{tracker}.log
    pub log: bool,
    pub useproxy: bool,
    pub reqMinute: i32,
    /// Rutracker topic fetch attempts under FlareSolverr (<=0 → 1 attempt).
    pub topicFetchAttempts: i32,
    pub login: LoginSettings,
    /// Computed from reqMinute; serialized for the config API, ignored on load.
    #[serde(skip_deserializing)]
    pub parseDelay: i32,
}

impl Default for TrackerSettings {
    fn default() -> Self {
        TrackerSettings::new("", 8)
    }
}

impl TrackerSettings {
    pub fn new(host: &str, req_minute: i32) -> Self {
        let mut t = TrackerSettings {
            host: host.to_string(),
            alias: None,
            feedUrl: None,
            cookie: None,
            log: true,
            useproxy: false,
            reqMinute: req_minute,
            topicFetchAttempts: 5,
            login: LoginSettings::default(),
            parseDelay: 0,
        };
        t.parseDelay = t.parse_delay();
        t
    }

    /// Delay between requests in ms derived from `reqMinute`.
    pub fn parse_delay(&self) -> i32 {
        if self.reqMinute == -1 {
            return 10;
        }
        if self.reqMinute >= 60 {
            return 1000;
        }
        if self.reqMinute <= 0 {
            return 60_000;
        }
        // Round up once, in milliseconds, to stay within the configured rate.
        60_000_u32.div_ceil(self.reqMinute as u32) as i32
    }

    /// Request host: alias when set, else host (`rqHost()`).
    pub fn rq_host(&self) -> String {
        match self.alias.as_deref() {
            Some(a) if !a.trim().is_empty() => a.to_string(),
            _ => self.host.clone(),
        }
    }

    /// Rewrite `uri` from host to alias when alias is set (`rqHost(uri)`).
    pub fn rq_host_uri(&self, uri: &str) -> String {
        match self.alias.as_deref() {
            Some(a) if !a.trim().is_empty() => uri.replace(&self.host, a),
            _ => uri.to_string(),
        }
    }

    pub fn cookie_opt(&self) -> Option<&str> {
        self.cookie.as_deref().filter(|c| !c.trim().is_empty())
    }

    pub fn login_u(&self) -> &str {
        self.login.u.as_deref().unwrap_or("")
    }

    pub fn login_p(&self) -> &str {
        self.login.p.as_deref().unwrap_or("")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Evercache {
    pub enable: bool,
    pub validHour: i32,
    pub maxOpenWriteTask: i32,
    pub dropCacheTake: i32,
}

impl Default for Evercache {
    fn default() -> Self {
        Evercache {
            enable: true,
            validHour: 1,
            maxOpenWriteTask: 2000,
            dropCacheTake: 200,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FlareSolverrSettings {
    pub enable: bool,
    pub url: String,
    pub crawlUrl: String,
    pub maxTimeoutMs: i32,
    pub sessionIdleMinutes: i32,
    pub maxSessions: i32,
    pub browserTimeoutRetries: i32,
    pub recycleAfterTimeouts: i32,
    pub guardedHours: i32,
    pub recheckMinutes: i32,
    /// Pause browser requests to a site whose recent browser requests mostly fail (see
    /// `crab_cloudflare::backoff`); the cffetch fast path keeps working.
    pub backoff: bool,
    /// First pause, minutes; doubles on every failed probe.
    pub backoffMinutes: i32,
    /// Longest pause, minutes.
    pub backoffMaxMinutes: i32,
}

impl Default for FlareSolverrSettings {
    fn default() -> Self {
        FlareSolverrSettings {
            enable: true,
            url: "http://127.0.0.1:8191/v1".into(),
            crawlUrl: String::new(),
            maxTimeoutMs: 300_000,
            sessionIdleMinutes: 30,
            maxSessions: 2,
            browserTimeoutRetries: 1,
            recycleAfterTimeouts: 3,
            guardedHours: 6,
            recheckMinutes: 30,
            backoff: true,
            backoffMinutes: 15,
            backoffMaxMinutes: 120,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CfFetchSettings {
    pub enable: bool,
    pub url: String,
    pub impersonate: String,
    pub timeoutSeconds: i32,
    pub maxConcurrent: i32,
    pub clearanceMinutes: i32,
    pub proxy: String,
}

impl Default for CfFetchSettings {
    fn default() -> Self {
        CfFetchSettings {
            enable: true,
            url: "http://127.0.0.1:8192/fetch".into(),
            impersonate: "chrome136".into(),
            timeoutSeconds: 25,
            maxConcurrent: 4,
            clearanceMinutes: 60,
            proxy: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProxySettings {
    pub pattern: Option<String>,
    pub useAuth: bool,
    pub BypassOnLocal: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    pub list: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchSettings {
    /// v1 fuzzy merge: false | auto | true.
    pub mergeV1: String,
    pub maxV1Pairs: i32,
    pub v1Sort: String,
    pub stripTrailingYear: bool,
    pub stripSeasonEpisode: bool,
    pub skipSeasonEpisodeFilter: bool,
    pub skipCatFilter: bool,
}

impl Default for SearchSettings {
    fn default() -> Self {
        SearchSettings {
            mergeV1: "auto".into(),
            maxV1Pairs: 4,
            v1Sort: "sid".into(),
            stripTrailingYear: true,
            stripSeasonEpisode: true,
            skipSeasonEpisodeFilter: false,
            skipCatFilter: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AllohaSettings {
    pub enable: bool,
    pub baseUrl: String,
    pub token: String,
    pub timeoutSeconds: i32,
    pub cacheHours: i32,
    pub filterByYear: bool,
}

impl Default for AllohaSettings {
    fn default() -> Self {
        AllohaSettings {
            enable: true,
            baseUrl: "https://apbugall.org".into(),
            token: "04941a9a3ca3ac16e2b4327347bbc1".into(),
            timeoutSeconds: 8,
            cacheHours: 24,
            filterByYear: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TorznabSettings {
    pub enable: bool,
    pub enrichTitles: bool,
}

impl Default for TorznabSettings {
    fn default() -> Self {
        TorznabSettings {
            enable: true,
            enrichTitles: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingOptions {
    pub defaultLevel: String,
    pub consoleTimestamp: bool,
    pub categories: Option<IndexMap<String, String>>,
    pub tracksConsoleDetail: bool,
    pub cronSkipFastMs: i32,
    /// Also write console lines to `Data/log/app.log` (`sync.log` for the sync categories).
    pub files: bool,
    /// Rotate a log file (`app.log` → `app.1.log`) once it exceeds this many MB.
    pub fileMaxMb: i32,
    /// Same for `sync.log`, which is chattier (every page and bucket); larger by default.
    pub syncFileMaxMb: i32,
}

impl Default for LoggingOptions {
    fn default() -> Self {
        LoggingOptions {
            defaultLevel: "Information".into(),
            consoleTimestamp: false,
            categories: None,
            tracksConsoleDetail: false,
            cronSkipFastMs: 100,
            files: true,
            fileMaxMb: 20,
            syncFileMaxMb: 50,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TracksIntervalConfig {
    pub task0: i32,
    pub task1: i32,
}

impl Default for TracksIntervalConfig {
    fn default() -> Self {
        TracksIntervalConfig {
            task0: 180,
            task1: 60,
        }
    }
}

/// Admin panel (`admin:` block): URL prefix, entry token and session lifetime.
/// The login password is the root `devkey`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminSettings {
    pub enable: bool,
    /// URL prefix, one segment `[a-z0-9_-]{2,32}` (see [`normalize_admin_path`]).
    pub path: String,
    /// Entry token required in `{path}?{token}` (`[A-Za-z0-9]`, generated on first start).
    pub token: String,
    pub sessionHours: i32,
}

impl Default for AdminSettings {
    fn default() -> Self {
        AdminSettings {
            enable: true,
            path: DEFAULT_ADMIN_PATH.into(),
            token: String::new(),
            sessionHours: 12,
        }
    }
}

/// WAF rate limit (`waf.rateLimit`): requests per client IP per rolling minute.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WafRateLimit {
    pub enable: bool,
    pub perMinute: i32,
    /// Automatic temporary ban when the limit is exceeded.
    pub banMinutes: i32,
}

impl Default for WafRateLimit {
    fn default() -> Self {
        WafRateLimit {
            enable: true,
            perMinute: 300,
            banMinutes: 15,
        }
    }
}

/// Web application firewall (`waf:` block). Dynamic lists and bans live in `Data/waf.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WafSettings {
    pub enable: bool,
    /// Keep the in-memory request log and statistics.
    pub logRequests: bool,
    /// Recent requests kept in memory (ring buffer).
    pub historySize: i32,
    pub rateLimit: WafRateLimit,
    /// Scanner bait path prefixes (case-insensitive): a hit bans the IP for `trapBanMinutes`.
    pub trapPaths: Vec<String>,
    pub trapBanMinutes: i32,
    /// Case-insensitive regexes; a matching User-Agent gets 403 and a `rateLimit.banMinutes` ban.
    pub blockUserAgents: Vec<String>,
    /// LAN/loopback clients are never rate-limited or banned.
    pub whitelistLan: bool,
    /// Refuse browser requests whose `Origin`/`Referer` host is neither in the admin domain
    /// whitelist (`Data/waf.json`) nor the server's own host. Requests without both pass.
    pub domainAllowlistOnly: bool,
}

impl Default for WafSettings {
    fn default() -> Self {
        WafSettings {
            enable: true,
            logRequests: true,
            historySize: 5000,
            rateLimit: WafRateLimit::default(),
            trapPaths: [
                "/.env",
                "/wp-admin",
                "/wp-login.php",
                "/.git/",
                "/phpmyadmin",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            trapBanMinutes: 1440,
            blockUserAgents: vec![],
            whitelistLan: true,
            domainAllowlistOnly: false,
        }
    }
}

pub const DEFAULT_ADMIN_PATH: &str = "/admin";

/// Top-level paths the admin panel must not shadow.
pub const ADMIN_RESERVED_PATHS: [&str; 20] = [
    "/",
    "/api",
    "/cron",
    "/dev",
    "/docs",
    "/swagger",
    "/sync",
    "/stats",
    "/torznab",
    "/health",
    "/version",
    "/lastupdatedb",
    "/jsondb",
    "/img",
    "/assets",
    "/openapi.yaml",
    "/opensearch.xml",
    "/sw.js",
    "/manifest.webmanifest",
    "/search",
];

/// Validate an admin URL prefix and return it in canonical form (`/name`).
/// Accepts `name`, `/name` or `/name/`; the segment must match `[a-z0-9_-]{2,32}`
/// and must not be one of [`ADMIN_RESERVED_PATHS`].
pub fn normalize_admin_path(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    let seg = t.strip_prefix('/').unwrap_or(t);
    let seg = seg.strip_suffix('/').unwrap_or(seg);
    let canonical = format!("/{seg}");
    if ADMIN_RESERVED_PATHS
        .iter()
        .any(|r| r.eq_ignore_ascii_case(&canonical))
    {
        return Err(format!("admin.path: путь «{canonical}» зарезервирован"));
    }
    let ok_len = (2..=32).contains(&seg.len());
    let ok_chars = seg
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !ok_len || !ok_chars {
        return Err("admin.path: один сегмент из [a-z0-9_-], длина 2-32 (например /admin)".into());
    }
    Ok(canonical)
}

/// Entry token format: `[A-Za-z0-9]{12,64}` (generated tokens are 18 characters).
pub fn is_valid_admin_token(token: &str) -> bool {
    (12..=64).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Root config object.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppOptions {
    pub listenip: String,
    pub listenport: u16,
    /// Additional trusted reverse proxy IPs or CIDRs (loopback is always trusted).
    pub trustedProxies: Vec<String>,
    /// New configurations use `xff`. Preserve the missing field in older documents
    /// across saves so the loopback compatibility rule survives unrelated edits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clientIpHeader: Option<String>,
    pub apikey: Option<String>,
    /// Admin panel password; also the access key for /dev/, /cron/ and /jsondb from outside the LAN.
    pub devkey: Option<String>,
    pub mergeduplicates: bool,
    pub mergenumduplicates: bool,
    pub openstats: bool,
    pub opensync: bool,
    pub tracks: bool,
    pub web: bool,
    /// 0 - all, 1 - day/month
    pub tracksmod: i32,
    pub tracksdelay: i32,
    pub trackslog: bool,
    pub tracksatempt: i32,
    pub tracksconcurrency: i32,
    pub tracksffptimeout: i32,
    pub tracksffptimeoutnosid: i32,
    pub tracksreadtimeout: i32,
    pub trackspeerwaittimeout: i32,
    pub tracksffpretry: i32,
    pub tracksminbufferkb: i32,
    pub tracksorphansweepmin: i32,
    pub trackscategory: String,
    #[serde(rename = "tracksinterval")]
    pub TracksInterval: TracksIntervalConfig,
    pub tsuri: Vec<String>,

    pub logFdb: bool,
    pub logFdbRetentionDays: i32,
    pub logFdbMaxSizeMb: i32,
    pub logFdbMaxFiles: i32,
    pub logParsers: bool,

    pub syncapi: Option<String>,
    /// Key this client sends to `syncapi` (`X-CrabIndex-Key`), issued on the host's Clients page.
    pub syncKey: Option<String>,
    /// Host side: answer `/sync/*` only to requests with a valid key (see the Clients page).
    pub syncRequireKey: bool,
    /// Host side: a CrabIndex client silent for this many hours raises a health signal; 0 - off.
    pub syncClientStaleHours: i32,
    pub synctrackers: Option<Vec<String>>,
    pub disable_trackers: Vec<String>,
    pub syncsport: bool,
    pub syncspidr: bool,
    pub maxreadfile: i32,
    /// Shard reads per second allowed to full passes over the FileDB (id index, statistics,
    /// data check, migrations, maintenance); 0 - unlimited. Searches are never paced.
    pub scanReadsPerSecond: i32,
    pub evercache: Evercache,
    pub fdbPathLevels: i32,
    /// minutes
    pub timeStatsUpdate: i32,
    /// minutes
    pub timeSync: i32,
    /// minutes
    pub timeSyncSpidr: i32,
    /// minutes between integrity checks against `syncapi` (bucket digest); 0 - off
    pub timeSyncCheck: i32,
    /// After a scheduled or manual data check (`/dev/CheckData`) that finds fixable rows, run
    /// the needed migrations right away (`/dev/FixAll`) instead of waiting for the operator.
    pub autoFixData: bool,
    pub saveCheckpointEveryNBatches: i32,

    pub Rutor: TrackerSettings,
    pub Megapeer: TrackerSettings,
    pub TorrentBy: TrackerSettings,
    pub Kinozal: TrackerSettings,
    pub NNMClub: TrackerSettings,
    pub Bitru: TrackerSettings,
    pub Toloka: TrackerSettings,
    pub Mazepa: TrackerSettings,
    pub Rutracker: TrackerSettings,
    pub Selezen: TrackerSettings,
    pub Lostfilm: TrackerSettings,
    pub Animelayer: TrackerSettings,
    pub Anidub: TrackerSettings,
    pub Anistar: TrackerSettings,
    pub Anibelka: TrackerSettings,
    pub Aniliberty: TrackerSettings,
    pub Anifilm: TrackerSettings,
    pub Leproduction: TrackerSettings,
    pub Viruseproject: TrackerSettings,
    pub Korsars: TrackerSettings,
    pub Ultradox: TrackerSettings,
    pub Knaben: TrackerSettings,
    pub Baibako: TrackerSettings,
    /// RuDub (ex-BaibaKoTV). Host mirrors rotate (rN.rudub.world).
    pub Rudub: TrackerSettings,
    /// SubsPlease - public anime API (1080p magnets only).
    pub SubsPlease: TrackerSettings,

    pub flaresolverr: FlareSolverrSettings,
    pub cffetch: CfFetchSettings,
    pub proxy: ProxySettings,
    pub search: SearchSettings,
    pub alloha: AllohaSettings,
    pub torznab: TorznabSettings,
    pub logging: LoggingOptions,
    pub globalproxy: Option<Vec<ProxySettings>>,
    pub admin: AdminSettings,
    pub waf: WafSettings,
    pub notify: NotifyOptions,
}

impl Default for AppOptions {
    fn default() -> Self {
        let t = TrackerSettings::new;
        let mut categories = IndexMap::new();
        categories.insert("parsers".to_string(), "None".to_string());
        AppOptions {
            listenip: "any".into(),
            listenport: 9117,
            trustedProxies: vec![],
            clientIpHeader: Some("xff".into()),
            apikey: None,
            devkey: None,
            mergeduplicates: true,
            mergenumduplicates: true,
            openstats: true,
            opensync: true,
            tracks: false,
            web: true,
            tracksmod: 0,
            tracksdelay: 20_000,
            trackslog: true,
            tracksatempt: 20,
            tracksconcurrency: 2,
            tracksffptimeout: 60,
            tracksffptimeoutnosid: 30,
            tracksreadtimeout: 30,
            trackspeerwaittimeout: 30,
            tracksffpretry: 2,
            tracksminbufferkb: 512,
            tracksorphansweepmin: 15,
            trackscategory: "crabindex".into(),
            TracksInterval: TracksIntervalConfig::default(),
            tsuri: vec!["http://127.0.0.1:8090".into()],
            logFdb: false,
            logFdbRetentionDays: 7,
            logFdbMaxSizeMb: 1024,
            logFdbMaxFiles: 0,
            logParsers: true,
            syncapi: None,
            syncKey: None,
            syncRequireKey: false,
            syncClientStaleHours: 6,
            synctrackers: None,
            disable_trackers: vec![],
            syncsport: true,
            syncspidr: true,
            maxreadfile: 200,
            scanReadsPerSecond: 600,
            evercache: Evercache::default(),
            fdbPathLevels: 2,
            timeStatsUpdate: 90,
            timeSync: 60,
            timeSyncSpidr: 60,
            timeSyncCheck: 1440,
            autoFixData: false,
            saveCheckpointEveryNBatches: 5,
            Rutor: t("http://rutor.info", 8),
            Megapeer: t("http://megapeer.vip", 5),
            TorrentBy: t("https://torrent.by", 8),
            Kinozal: t("https://kinozal.guru", 3),
            NNMClub: t("https://nnmclub.to", 8),
            Bitru: t("https://bitru.org", 8),
            Toloka: t("https://toloka.to", 8),
            Mazepa: t("https://mazepa.to", 8),
            Rutracker: t("https://rutracker.org", 8),
            Selezen: t("https://use.selezen.club", 8),
            Lostfilm: t("https://www.lostfilm.tv", 8),
            Animelayer: t("https://animelayer.ru", 8),
            Anidub: t("https://tr.anidub.com", 8),
            Anistar: t("https://anistar.org", 8),
            Anibelka: t("https://anibelka.com", 8),
            Aniliberty: t("https://aniliberty.top", 8),
            Anifilm: t("https://anifilm.pro", 8),
            Leproduction: t("https://www.le-production.online", 8),
            Viruseproject: t("https://viruseproject.tv", 8),
            Korsars: t("https://korsars.pro", 8),
            Ultradox: t("https://ultradox.vip", 8),
            Knaben: t("https://api.knaben.org", 8),
            Baibako: t("http://baibako.tv", 8),
            Rudub: t("https://r4.rudub.world", 8),
            SubsPlease: t("https://subsplease.org", 8),
            flaresolverr: FlareSolverrSettings::default(),
            cffetch: CfFetchSettings::default(),
            proxy: ProxySettings::default(),
            search: SearchSettings::default(),
            alloha: AllohaSettings::default(),
            torznab: TorznabSettings::default(),
            logging: LoggingOptions {
                categories: Some(categories),
                ..LoggingOptions::default()
            },
            globalproxy: None,
            admin: AdminSettings::default(),
            waf: WafSettings::default(),
            notify: NotifyOptions::default(),
        }
    }
}

impl AppOptions {
    /// Re-derive computed fields after deserialization.
    fn finalize(mut self) -> Self {
        // Parsers append paths with their own leading slash. Leave legacy
        // query strings and non-URL values unchanged for the config editor.
        fn trim_address(value: &mut String) {
            if value.contains("://") && !value.contains(['?', '#']) {
                value.truncate(value.trim_end_matches('/').len());
            }
        }

        for t in self.trackers_mut() {
            trim_address(&mut t.host);
            if let Some(alias) = &mut t.alias {
                trim_address(alias);
            }
            t.parseDelay = t.parse_delay();
        }
        self
    }

    fn trackers_mut(&mut self) -> [&mut TrackerSettings; 25] {
        [
            &mut self.Rutor,
            &mut self.Megapeer,
            &mut self.TorrentBy,
            &mut self.Kinozal,
            &mut self.NNMClub,
            &mut self.Bitru,
            &mut self.Toloka,
            &mut self.Mazepa,
            &mut self.Rutracker,
            &mut self.Selezen,
            &mut self.Lostfilm,
            &mut self.Animelayer,
            &mut self.Anidub,
            &mut self.Anistar,
            &mut self.Anibelka,
            &mut self.Aniliberty,
            &mut self.Anifilm,
            &mut self.Leproduction,
            &mut self.Viruseproject,
            &mut self.Korsars,
            &mut self.Ultradox,
            &mut self.Knaben,
            &mut self.Baibako,
            &mut self.Rudub,
            &mut self.SubsPlease,
        ]
    }

    /// Tracker settings by slug / field name, case-insensitive (`GetTrackerSettings`).
    pub fn tracker(&self, name: &str) -> Option<&TrackerSettings> {
        let n = name.to_ascii_lowercase();
        Some(match n.as_str() {
            "rutor" => &self.Rutor,
            "megapeer" => &self.Megapeer,
            "torrentby" => &self.TorrentBy,
            "kinozal" => &self.Kinozal,
            "nnmclub" => &self.NNMClub,
            "bitru" => &self.Bitru,
            "toloka" => &self.Toloka,
            "mazepa" => &self.Mazepa,
            "rutracker" => &self.Rutracker,
            "selezen" => &self.Selezen,
            "lostfilm" => &self.Lostfilm,
            "animelayer" => &self.Animelayer,
            "anidub" => &self.Anidub,
            "anistar" => &self.Anistar,
            "anibelka" => &self.Anibelka,
            "aniliberty" => &self.Aniliberty,
            "anifilm" => &self.Anifilm,
            "leproduction" => &self.Leproduction,
            "viruseproject" => &self.Viruseproject,
            "korsars" => &self.Korsars,
            "ultradox" => &self.Ultradox,
            "knaben" => &self.Knaben,
            "baibako" => &self.Baibako,
            "rudub" => &self.Rudub,
            "subsplease" => &self.SubsPlease,
            _ => return None,
        })
    }

    /// Per-tracker parser log switch.
    pub fn tracker_log_enabled(&self, tracker: &str) -> bool {
        if !self.logParsers || tracker.trim().is_empty() {
            return false;
        }
        match self.tracker(tracker) {
            Some(t) => t.log,
            None => self.logParsers,
        }
    }

    /// Admin URL prefix in effect: the configured one when valid, else `/admin`.
    pub fn admin_path(&self) -> String {
        normalize_admin_path(&self.admin.path).unwrap_or_else(|_| DEFAULT_ADMIN_PATH.to_string())
    }

    pub fn is_tracker_disabled(&self, tracker: &str) -> bool {
        self.disable_trackers
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(tracker.trim()))
    }
}

/// Every tracker slug known to the app (lowercase).
pub const TRACKER_SLUGS: [&str; 25] = [
    "anibelka",
    "anidub",
    "anifilm",
    "aniliberty",
    "animelayer",
    "anistar",
    "baibako",
    "bitru",
    "kinozal",
    "knaben",
    "korsars",
    "leproduction",
    "lostfilm",
    "mazepa",
    "megapeer",
    "nnmclub",
    "rudub",
    "rutor",
    "rutracker",
    "selezen",
    "subsplease",
    "toloka",
    "torrentby",
    "ultradox",
    "viruseproject",
];

// ---------------------------------------------------------------------------
// Loader
// ---------------------------------------------------------------------------

pub const CONFIG_FILE_YAML: &str = "init.yaml";
pub const CONFIG_FILE_JSON: &str = "init.conf";

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ConfigSourceInfo {
    pub path: Option<String>,
    pub format: Option<String>,
    pub exists: bool,
    #[serde(with = "crate::time::net_opt")]
    pub lastModifiedUtc: Option<chrono::DateTime<chrono::Utc>>,
}

/// Only an absent file allows fallback. An unreadable file or a dangling
/// symlink must reach the loader so it can report the actual failure.
pub fn get_config_source() -> Option<(String, SystemTime)> {
    for path in [CONFIG_FILE_YAML, CONFIG_FILE_JSON] {
        let modified = match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => Err(error),
            Ok(meta) if meta.is_symlink() => std::fs::metadata(path).and_then(|m| m.modified()),
            Ok(meta) => meta.modified(),
        };
        return Some((path.to_owned(), modified.unwrap_or(SystemTime::UNIX_EPOCH)));
    }
    None
}

pub fn format_for_path(path: &str) -> &'static str {
    let l = path.to_ascii_lowercase();
    if l.ends_with(".yaml") || l.ends_with(".yml") {
        "yaml"
    } else {
        "json"
    }
}

pub fn get_config_source_info() -> ConfigSourceInfo {
    match get_config_source() {
        Some((path, lw)) => ConfigSourceInfo {
            format: Some(format_for_path(&path).to_string()),
            path: Some(path),
            exists: true,
            lastModifiedUtc: Some(chrono::DateTime::<chrono::Utc>::from(lw)),
        },
        None => ConfigSourceInfo::default(),
    }
}

pub fn detect_config_format(content: &str, fallback: &str) -> String {
    let t = content.trim_start();
    if t.is_empty() {
        return fallback.to_string();
    }
    if t.starts_with('{') || t.starts_with('[') {
        return "json".into();
    }
    if t.starts_with("---") || t.contains(':') {
        return "yaml".into();
    }
    fallback.to_string()
}

/// JSON would turn .nan and .inf into null, which means "use the default"
/// during the merge. Check the original YAML values before that conversion.
fn has_non_finite_number(value: &serde_yaml::Value) -> bool {
    use serde_yaml::Value as Yaml;
    match value {
        Yaml::Number(n) => !n.is_finite(),
        Yaml::Sequence(items) => items.iter().any(has_non_finite_number),
        Yaml::Mapping(fields) => fields.values().any(has_non_finite_number),
        Yaml::Tagged(tagged) => has_non_finite_number(&tagged.value),
        _ => false,
    }
}

/// A truncated document must never become an implicit request for defaults.
/// Parser diagnostics can include secrets, so report only the location.
pub fn parse_to_value(content: &str, format: &str) -> Result<Value, String> {
    let yaml = format.eq_ignore_ascii_case("yaml") || format.eq_ignore_ascii_case("yml");
    let value: Value = if yaml {
        let document: serde_yaml::Value =
            serde_yaml::from_str(content).map_err(|error| match error.location() {
                Some(at) => format!("invalid YAML at line {}, column {}", at.line(), at.column()),
                None => "invalid YAML".to_owned(),
            })?;
        if let Some(fields) = document.as_mapping() {
            for (key, value) in fields {
                if has_non_finite_number(value) {
                    let name = key.as_str().unwrap_or("YAML");
                    return Err(format!("{name}: ожидается конечное число"));
                }
            }
        }
        serde_yaml::from_value(document).map_err(|_| "invalid YAML value")?
    } else {
        serde_json::from_str(&strip_json_comments(content)).map_err(|error| {
            format!(
                "invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            )
        })?
    };
    if !value.is_object() {
        return Err("expected a configuration object at the document root".into());
    }
    Ok(value)
}

/// Replace comments outside strings with whitespace so tokens remain separate
/// and JSON errors refer to the original line numbers.
pub fn strip_json_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    let mut in_str = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                while let Some(&n) = chars.peek() {
                    if n == '\n' {
                        break;
                    }
                    chars.next();
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                // Leave the opening marker invalid unless a matching end is found.
                let start = out.len();
                out.push_str("/*");
                while let Some(n) = chars.next() {
                    if n == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        out.replace_range(start..start + 2, "  ");
                        out.push_str("  ");
                        break;
                    }
                    out.push(if matches!(n, '\r' | '\n') { n } else { ' ' });
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Deep-merge a user JSON document over defaults and deserialize.
pub fn options_from_value(user: Value) -> Result<AppOptions, String> {
    let mut base = serde_json::to_value(AppOptions::default()).map_err(|e| e.to_string())?;
    let fields = user.as_object().ok_or("expected a configuration object")?;
    if find_key_ci(fields, "clientIpHeader").is_none() {
        base["clientIpHeader"] = Value::Null;
    }
    merge_into(&mut base, user, "")?;
    let options: AppOptions = serde_path_to_error::deserialize(base)
        .map_err(|error| format!("{}: invalid type or value out of range", error.path()))?;
    Ok(options.finalize())
}

pub fn parse_config_content(content: &str, format: &str) -> Result<AppOptions, String> {
    options_from_value(parse_to_value(content, format)?)
}

/// The editor and the file loader must agree on what the HTTP server can bind.
pub fn listen_addr(listenip: &str, port: u16) -> Result<SocketAddr, &'static str> {
    if port == 0 {
        return Err("listenport: значение должно быть от 1 до 65535");
    }
    let input = listenip.trim();
    let ip = if input.is_empty() || input.eq_ignore_ascii_case("any") {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        input
            .parse::<IpAddr>()
            .map_err(|_| "listenip: ожидается 'any' или корректный IP-адрес")?
    };
    Ok(SocketAddr::new(ip, port))
}

pub fn load_from_file(path: &str) -> Result<AppOptions, String> {
    let meta = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("expected a regular configuration file".into());
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let text = text.trim_start_matches('\u{feff}');
    let options = parse_config_content(text, format_for_path(path))?;
    listen_addr(&options.listenip, options.listenport)?;
    Ok(options)
}

fn find_key_ci(map: &Map<String, Value>, key: &str) -> Option<String> {
    if map.contains_key(key) {
        return Some(key.to_string());
    }
    map.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned()
}

/// Boolean strings supported by both the file loader and the admin editor.
pub fn parse_bool_str(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" | "" => Some(false),
        _ => None,
    }
}

/// Apply the same conversions to files and editor input. Invalid scalars must
/// be rejected before they can be truncated or silently replaced by defaults.
fn merge_into(base: &mut Value, user: Value, path: &str) -> Result<(), String> {
    match (base, user) {
        (_, Value::Null) => {}
        (Value::Object(b), Value::Object(u)) => {
            for (k, v) in u {
                let key = find_key_ci(b, &k).unwrap_or(k);
                match b.get_mut(&key) {
                    Some(bv) => {
                        let field = if path.is_empty() {
                            key
                        } else {
                            format!("{path}.{key}")
                        };
                        merge_into(bv, v, &field)?;
                    }
                    None => {
                        b.insert(key, v);
                    }
                }
            }
        }
        (Value::Object(_), _) => return Err(format!("{path}: ожидается объект")),
        (b @ Value::Number(_), value) => {
            let number = match value {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            };
            let integer = number
                .filter(|n| n.fract() == 0.0)
                .ok_or_else(|| format!("{path}: ожидается целое число"))?;
            *b = Value::from(integer as i64);
        }
        (b @ Value::Bool(_), value) => {
            let boolean = match value {
                Value::Bool(v) => Some(v),
                Value::String(s) => parse_bool_str(&s),
                Value::Number(n) => n.as_i64().map(|n| n != 0),
                _ => None,
            };
            *b = Value::Bool(boolean.ok_or_else(|| format!("{path}: ожидается true или false"))?);
        }
        (b @ Value::String(_), Value::Number(n)) => *b = Value::String(n.to_string()),
        (b @ Value::String(_), Value::Bool(x)) => *b = Value::String(x.to_string()),
        (b, u) => *b = u,
    }
    Ok(())
}

/// Render a JSON config object as yaml ("---\n" prefixed, nulls omitted) or indented json.
pub fn render_config_value(data: &Value, format: &str) -> String {
    if format.eq_ignore_ascii_case("json") {
        return serde_json::to_string_pretty(data).unwrap_or_else(|_| "{}".into());
    }
    let cleaned = strip_nulls(data.clone());
    let yaml = serde_yaml::to_string(&cleaned).unwrap_or_default();
    format!("---\n{yaml}")
}

fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(strip_nulls).collect()),
        x => x,
    }
}

/// Atomic write via temp file + rename. A symlinked target (Docker: `/app/init.yaml` →
/// config volume) is written through, so the link survives and the volume gets the change.
pub fn write_atomically(path: &str, content: &str) -> std::io::Result<()> {
    write_atomically_with_mode(path, content, None)
}

/// Atomic write that always restricts permissions to `0600` on Unix (for configs, keys, secrets).
pub fn write_atomically_private(path: &str, content: &str) -> std::io::Result<()> {
    write_atomically_with_mode(path, content, Some(0o600))
}

fn write_atomically_with_mode(
    path: &str,
    content: &str,
    forced_mode: Option<u32>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let is_link = std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let resolved;
    let path = if is_link {
        resolved = std::fs::canonicalize(path)?.to_string_lossy().to_string();
        resolved.as_str()
    } else {
        path
    };
    if let Some(dir) = Path::new(path).parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = format!("{path}.tmp.{}.{seq}", std::process::id());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    let target_mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = forced_mode.or_else(|| {
            std::fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o777)
        });
        if let Some(m) = mode {
            opts.mode(m);
        }
        mode
    };
    #[cfg(not(unix))]
    let _ = forced_mode;

    let mut file = opts.open(&tmp)?;
    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|_| file.flush())
    {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    #[cfg(unix)]
    if let Some(m) = target_mode {
        use std::os::unix::fs::PermissionsExt;
        // Override umask when creating private files or preserving an existing mode.
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Provider (current config + hot reload)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CacheState {
    source: Option<(String, SystemTime)>,
    last_error: Option<String>,
}

static CURRENT: Lazy<ArcSwapOption<AppOptions>> = Lazy::new(ArcSwapOption::empty);
static STATE: Lazy<Mutex<CacheState>> = Lazy::new(|| Mutex::new(CacheState::default()));
type ChangeCb = Box<dyn Fn(&AppOptions) + Send + Sync>;
static CALLBACKS: Lazy<Mutex<Vec<ChangeCb>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Entry points handle a failed first load before starting any work. No
/// configuration is published until a file loads or both files are absent.
pub fn try_conf() -> Result<Arc<AppOptions>, String> {
    if let Some(current) = CURRENT.load_full() {
        return Ok(current);
    }
    refresh(None)
}

/// Infallible for workers once startup has succeeded.
pub fn conf() -> Arc<AppOptions> {
    try_conf().expect("configuration must load before starting workers")
}

/// Register a callback fired after a config reload.
pub fn on_change(cb: impl Fn(&AppOptions) + Send + Sync + 'static) {
    CALLBACKS.lock().push(Box::new(cb));
}

/// A setting that makes this host noticeably slower than it needs to be. Shown on the admin
/// Overview and logged at startup / config reload: installs made from the old
/// `Data/example.yaml` carry these (evercache off, stats every 15 min), and updates keep the
/// user's config, so the template fix alone never reaches them.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PerformanceHint {
    /// `evercache_off` or `stats_too_frequent`; the panel maps it to text.
    pub id: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes: Option<i32>,
}

pub fn performance_hints(c: &AppOptions) -> Vec<PerformanceHint> {
    let mut v = Vec::new();
    if !c.evercache.enable {
        v.push(PerformanceHint {
            id: "evercache_off",
            minutes: None,
        });
    }
    // -1 pauses the stats job; that is a deliberate choice, not a hint.
    if c.timeStatsUpdate > 0 && c.timeStatsUpdate < 60 {
        v.push(PerformanceHint {
            id: "stats_too_frequent",
            minutes: Some(c.timeStatsUpdate),
        });
    }
    v
}

#[cfg(test)]
mod performance_hint_tests {
    use super::*;

    #[test]
    fn defaults_produce_no_hints() {
        assert!(performance_hints(&AppOptions::default()).is_empty());
    }

    #[test]
    fn old_template_values_are_flagged() {
        let mut c = AppOptions::default();
        c.evercache.enable = false;
        c.timeStatsUpdate = 15;
        let ids: Vec<_> = performance_hints(&c)
            .iter()
            .map(|h| (h.id, h.minutes))
            .collect();
        assert_eq!(
            ids,
            [("evercache_off", None), ("stats_too_frequent", Some(15))]
        );
    }

    #[test]
    fn paused_stats_and_hourly_are_fine() {
        let mut c = AppOptions::default();
        c.timeStatsUpdate = -1;
        assert!(performance_hints(&c).is_empty());
        c.timeStatsUpdate = 60;
        assert!(performance_hints(&c).is_empty());
    }
}

fn notify_change(c: &AppOptions) {
    for cb in CALLBACKS.lock().iter() {
        cb(c);
    }
}

/// Poll the active file. On error the previous snapshot stays live. Retry on
/// the next poll even if a permissions repair did not change the file's mtime.
pub fn refresh_if_changed(force_log_label: Option<&str>) {
    if let Err(error) = refresh(force_log_label) {
        let mut state = STATE.lock();
        if state.last_error.as_ref() != Some(&error) {
            crate::log::error(crate::log::cat::CONFIG, &error);
            state.last_error = Some(error);
        }
    }
}

fn refresh(force_log_label: Option<&str>) -> Result<Arc<AppOptions>, String> {
    let mut state = STATE.lock();
    let previous = CURRENT.load_full();
    let source = get_config_source();
    if let Some(current) = &previous {
        let unchanged = state.source == source && state.last_error.is_none();
        if source.is_none() || unchanged {
            if let Some(label) = force_log_label {
                log_safe_config(label, None);
            }
            return Ok(current.clone());
        }
    }

    let (options, label) = match &source {
        Some((path, _)) => {
            let options = load_from_file(path).map_err(|error| format!("{path}: {error}"))?;
            let label = if state.source.is_some() {
                "config (reload)"
            } else {
                "config (start)"
            };
            (options, label)
        }
        None => (AppOptions::default(), "config (default)"),
    };
    let current = Arc::new(options);
    state.source = source.clone();
    state.last_error = None;
    CURRENT.store(Some(current.clone()));
    drop(state);

    crate::log::apply(&current);
    let path = source.as_ref().map(|(path, _)| path.as_str());
    log_safe_config(force_log_label.unwrap_or(label), path);
    if previous.is_some() && force_log_label.is_none() {
        notify_change(&current);
    }
    Ok(current)
}

/// Reload from a just-written file (config save API).
pub fn reload_from_disk(path: &str) -> Result<(), String> {
    let mut state = STATE.lock();
    let modified = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let current = Arc::new(load_from_file(path)?);
    state.source = Some((path.to_owned(), modified));
    state.last_error = None;
    CURRENT.store(Some(current.clone()));
    drop(state);

    crate::log::apply(&current);
    log_safe_config("config (saved)", Some(path));
    notify_change(&current);
    Ok(())
}

/// Replace current config in memory (tests / tools).
pub fn set_current(c: AppOptions) {
    CURRENT.store(Some(Arc::new(c.finalize())));
}

/// Keys whose values are redacted in logs / config API.
pub const SENSITIVE_KEYS: [&str; 11] = [
    "apikey",
    "devkey",
    "cookie",
    "u",
    "p",
    "username",
    "password",
    "token",
    "telegramToken",
    "webhookUrl",
    "syncKey",
];

pub fn is_sensitive_key(key: &str) -> bool {
    SENSITIVE_KEYS.iter().any(|k| k.eq_ignore_ascii_case(key))
}

/// Mask `user:pass@` inside URLs such as `http://user:pass@proxy:8080` or `socks5://u:p@host`.
fn redact_url_userinfo(s: &str) -> Option<String> {
    if !s.contains("://") || !s.contains('@') {
        return None;
    }
    let mut u = url::Url::parse(s).ok()?;
    if u.username().is_empty() && u.password().is_none() {
        return None;
    }
    let _ = u.set_username("***");
    if u.password().is_some() {
        let _ = u.set_password(Some("***"));
    }
    Some(u.into())
}

/// Redact sensitive values in place (non-empty strings → "***").
pub fn redact_sensitive(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, val) in m.iter_mut() {
                if is_sensitive_key(k) {
                    if let Value::String(s) = val {
                        if !s.is_empty() {
                            *val = Value::String("***".into());
                        }
                    }
                } else {
                    redact_sensitive(val);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact_sensitive),
        Value::String(s) => {
            if let Some(masked) = redact_url_userinfo(s) {
                *s = masked;
            }
        }
        _ => {}
    }
}

/// Current config as JSON (optionally redacted) - `GetConfigData`.
pub fn config_value(redact: bool) -> Value {
    let mut v = serde_json::to_value(&*conf()).unwrap_or(Value::Object(Map::new()));
    if redact {
        redact_sensitive(&mut v);
    }
    v
}

pub fn safe_config_json() -> String {
    serde_json::to_string_pretty(&config_value(true)).unwrap_or_else(|_| "{}".into())
}

fn log_safe_config(label: &str, source: Option<&str>) {
    let src = source.map(|s| format!(" from {s}")).unwrap_or_default();
    crate::log::info(
        crate::log::cat::CONFIG,
        format!(
            "[{}] {label}{src} applied (sensitive data redacted):",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        ),
    );
    crate::log::info(crate::log::cat::CONFIG, safe_config_json());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_conf_call_does_not_deadlock() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = conf();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "conf() deadlocked"
        );
    }

    #[test]
    fn request_intervals_round_up_to_milliseconds() {
        for (rate, delay) in [
            (-2, 60_000),
            (-1, 10),
            (0, 60_000),
            (3, 20_000),
            (7, 8572),
            (8, 7500),
            (30, 2000),
            (60, 1000),
            (120, 1000),
        ] {
            assert_eq!(TrackerSettings::new("", rate).parse_delay(), delay);
        }
        for rate in 1..=60 {
            let delay = TrackerSettings::new("", rate).parse_delay();
            assert!(delay * rate >= 60_000);
            assert!((delay - 1) * rate < 60_000);
        }
    }

    #[test]
    fn kinozal_defaults_to_three_requests_and_honours_explicit_limits() {
        let config = parse_config_content("Kinozal: {log: false}", "yaml").unwrap();
        assert_eq!(config.Kinozal.reqMinute, 3);
        assert_eq!(config.Kinozal.parseDelay, 20_000);
        let existing =
            parse_config_content("Kinozal: {reqMinute: 8, parseDelay: 7000}", "yaml").unwrap();
        assert_eq!(existing.Kinozal.reqMinute, 8);
        assert_eq!(existing.Kinozal.parseDelay, 7500);
    }

    #[test]
    fn yaml_populates_over_defaults() {
        let y = "---\nlistenport: \"9200\"\nrutor:\n  log: false\nevercache:\n  enable: false\nlogging:\n  categories:\n    sync: Warning\n";
        let c = parse_config_content(y, "yaml").unwrap();
        assert_eq!(c.listenport, 9200);
        assert_eq!(c.Rutor.host, "http://rutor.info");
        assert!(!c.Rutor.log);
        assert!(!c.evercache.enable);
        assert_eq!(c.evercache.validHour, 1);
        let cats = c.logging.categories.unwrap();
        assert_eq!(cats.get("parsers").map(String::as_str), Some("None"));
        assert_eq!(cats.get("sync").map(String::as_str), Some("Warning"));
        assert_eq!(c.Megapeer.parseDelay, 12000);
    }

    #[test]
    fn config_requires_an_object_even_when_the_file_is_empty_or_truncated() {
        for (format, content) in [
            ("yaml", ""),
            ("yaml", "---\n# incomplete file\n"),
            ("yaml", "null"),
            ("yaml", "[]"),
            ("yaml", "listenport 9200"),
            ("json", "null"),
            ("json", "[]"),
        ] {
            assert!(
                parse_config_content(content, format).is_err(),
                "{content:?}"
            );
        }
        assert!(parse_config_content("{}", "yaml").is_ok());
        assert!(parse_config_content("{}", "json").is_ok());
    }

    #[test]
    fn invalid_fields_report_the_path_without_echoing_values() {
        for (content, field) in [
            ("tracks: {enable: false}", "tracks"),
            ("listenport: private-value", "listenport"),
            ("listenport: 9117.8", "listenport"),
            ("rutor: {reqMinute: private-value}", "Rutor.reqMinute"),
            ("admin: {enable: private-value}", "admin.enable"),
            ("admin: {token: [private-value]}", "admin.token"),
            ("tsuri: private-value", "tsuri"),
        ] {
            let error = parse_config_content(content, "yaml").unwrap_err();
            assert!(error.contains(field), "{field}: {error}");
            assert!(!error.contains("private-value"));
        }
    }

    #[test]
    fn yaml_rejects_duplicate_keys_and_non_finite_values_before_json_conversion() {
        for content in [
            "listenport: .nan",
            "listenport: .inf",
            "admin: {sessionHours: -.Inf}",
            "tsuri: [.NaN]",
            "listenport: 9200\nlistenport: 9117",
            "admin:\n  enable: true\n  enable: false",
        ] {
            assert!(parse_config_content(content, "yaml").is_err(), "{content}");
        }
    }

    #[test]
    fn valid_legacy_scalars_and_null_fields_still_load() {
        let content = r#"
            listenport: "9211"
            web: "yes"
            tracks: "off"
            timeSync: 7.0
            admin:
              sessionHours: null
        "#;
        let config = parse_config_content(content, "yaml").unwrap();
        assert_eq!(config.listenport, 9211);
        assert!(config.web);
        assert!(!config.tracks);
        assert_eq!(config.timeSync, 7);
        assert_eq!(config.admin.sessionHours, 12);
    }

    #[cfg(unix)]
    #[test]
    fn write_keeps_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("crab-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("init.yaml");
        std::fs::write(&f, "a").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomically(f.to_str().unwrap(), "b").unwrap();
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_through_symlink_keeps_link() {
        let dir = std::env::temp_dir().join(format!("crab-cfg-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("vol")).unwrap();
        let real = dir.join("vol/init.yaml");
        let link = dir.join("init.yaml");
        std::fs::write(&real, "a").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomically(link.to_str().unwrap(), "b").unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "b");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn incomplete_json_comments_and_split_numbers_are_rejected() {
        for invalid in [r#"{} /* unfinished"#, r#"{"listenport": 91/*x*/17}"#] {
            assert!(parse_config_content(invalid, "json").is_err());
        }
        let valid = parse_config_content("{/*\ncomment\n*/\n}", "json").unwrap();
        assert_eq!(valid.listenport, 9117);
        let error = parse_config_content("{/*\ncomment\n*/\ninvalid}", "json").unwrap_err();
        assert!(error.contains("line 4"), "{error}");
    }

    #[test]
    fn json_with_comments_parses() {
        let j = "{\n  // port\n  \"listenport\": 9300, /* inline */\n  \"apikey\": \"a//b\"\n}";
        let c = parse_config_content(j, "json").unwrap();
        assert_eq!(c.listenport, 9300);
        assert_eq!(c.apikey.as_deref(), Some("a//b"));
        let e = parse_config_content(include_str!("../../../Data/example.conf"), "json");
        assert!(e.is_ok(), "{e:?}");
    }

    #[test]
    fn admin_path_validation() {
        assert_eq!(normalize_admin_path("/admin").unwrap(), "/admin");
        assert_eq!(normalize_admin_path("panel_1").unwrap(), "/panel_1");
        assert_eq!(normalize_admin_path(" /my-panel/ ").unwrap(), "/my-panel");
        for bad in [
            "/",
            "",
            "/a",
            "/Admin",
            "/a/b",
            "/x y",
            "/адм",
            "/api",
            "/cron",
            "/STATS",
            "/docs/",
            "/sw.js",
            "/search",
            &format!("/{}", "a".repeat(33)),
        ] {
            assert!(normalize_admin_path(bad).is_err(), "{bad} accepted");
        }
        for r in ADMIN_RESERVED_PATHS {
            assert!(normalize_admin_path(r).is_err(), "{r} accepted");
        }
        let mut c = AppOptions::default();
        assert_eq!(c.admin_path(), "/admin");
        c.admin.path = "/api".into();
        assert_eq!(c.admin_path(), "/admin");
        c.admin.path = "/secret-door".into();
        assert_eq!(c.admin_path(), "/secret-door");
        assert!(is_valid_admin_token("Z0mt0N7r2hoUM2TuOk"));
        assert!(!is_valid_admin_token("short"));
        assert!(!is_valid_admin_token("Z0mt0N7r2hoUM2TuO&"));
    }

    #[test]
    fn config_log_masks_tracker_username_password_and_session() {
        let mut config = AppOptions::default();
        config.Kinozal.login.u = Some("private-user".into());
        config.Kinozal.login.p = Some("private-password".into());
        config.Kinozal.cookie = Some("private-cookie".into());
        let mut value = serde_json::to_value(&config).unwrap();
        redact_sensitive(&mut value);

        let tracker = &value["Kinozal"];
        assert_eq!(tracker["login"]["u"], "***");
        assert_eq!(tracker["login"]["p"], "***");
        assert_eq!(tracker["cookie"], "***");
        assert_eq!(tracker["host"], config.Kinozal.host);
        assert!(!value.to_string().contains("private-"));
    }

    #[test]
    fn admin_block_parses_and_token_is_redacted() {
        let c = parse_config_content(
            "admin:\n  path: /panel\n  token: abcDEF123456789xyz\n  sessionHours: \"3\"\n",
            "yaml",
        )
        .unwrap();
        assert!(c.admin.enable);
        assert_eq!(c.admin.path, "/panel");
        assert_eq!(c.admin.sessionHours, 3);
        let mut v = serde_json::to_value(&c).unwrap();
        redact_sensitive(&mut v);
        assert_eq!(v["admin"]["token"], "***");
        assert_eq!(v["admin"]["path"], "/panel");
        assert_eq!(AppOptions::default().admin.sessionHours, 12);
    }

    #[test]
    fn example_yaml_parses() {
        let y = include_str!("../../../Data/example.yaml");
        let c = parse_config_content(y, "yaml").unwrap();
        assert_eq!(c.Rutracker.reqMinute, 30);
        assert_eq!(
            c.globalproxy.unwrap()[0].pattern.as_deref(),
            Some("\\.onion")
        );
        assert_eq!(c.admin.path, "/admin");
        assert!(c.admin.token.is_empty());
        assert_eq!(c.admin.sessionHours, 12);
        assert!(c.waf.enable);
        assert_eq!(c.waf.rateLimit.perMinute, 300);
        assert_eq!(c.waf.trapPaths.len(), 5);
        let j = parse_config_content(include_str!("../../../Data/example.conf"), "json").unwrap();
        for tracker in [&c.Kinozal, &j.Kinozal] {
            assert_eq!(tracker.reqMinute, 3);
            assert_eq!(tracker.parseDelay, 20_000);
        }
        assert_eq!(j.admin.path, "/admin");
        assert_eq!(j.waf.trapBanMinutes, 1440);
        assert_eq!(j.waf.historySize, 5000);
        assert!(!c.waf.domainAllowlistOnly && !j.waf.domainAllowlistOnly);
    }

    #[test]
    fn waf_block_defaults_and_partial_override() {
        let d = AppOptions::default().waf;
        assert!(d.enable && d.logRequests && d.whitelistLan && d.rateLimit.enable);
        assert_eq!(
            (
                d.historySize,
                d.rateLimit.perMinute,
                d.rateLimit.banMinutes,
                d.trapBanMinutes
            ),
            (5000, 300, 15, 1440)
        );
        assert_eq!(
            d.trapPaths,
            [
                "/.env",
                "/wp-admin",
                "/wp-login.php",
                "/.git/",
                "/phpmyadmin"
            ]
        );
        assert!(d.blockUserAgents.is_empty());
        assert!(!d.domainAllowlistOnly);
        let c = parse_config_content(
            "waf:\n  rateLimit:\n    perMinute: \"60\"\n  blockUserAgents: [sqlmap]\n",
            "yaml",
        )
        .unwrap();
        assert_eq!(c.waf.rateLimit.perMinute, 60);
        assert_eq!(c.waf.rateLimit.banMinutes, 15);
        assert!(c.waf.enable);
        assert_eq!(c.waf.blockUserAgents, ["sqlmap"]);
        assert_eq!(c.waf.trapPaths.len(), 5);
    }
}
