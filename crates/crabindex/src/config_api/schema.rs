// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Settings form schema (groups/fields for the admin settings UI) and model validation rules.

use crab_core::config::AppOptions;
pub use crab_core::config::{
    is_sensitive_key as is_sensitive_field, SENSITIVE_KEYS as SENSITIVE_FIELD_NAMES,
};
use serde_json::{json, Value};

pub const KNOWN_TRACKER_SLUGS: [&str; 25] = [
    "rutracker",
    "rutor",
    "kinozal",
    "nnmclub",
    "megapeer",
    "bitru",
    "toloka",
    "mazepa",
    "lostfilm",
    "baibako",
    "torrentby",
    "selezen",
    "animelayer",
    "anidub",
    "anistar",
    "anibelka",
    "aniliberty",
    "knaben",
    "leproduction",
    "viruseproject",
    "anifilm",
    "korsars",
    "ultradox",
    "rudub",
    "subsplease",
];

pub const TRACKER_BLOCK_NAMES: [&str; 25] = [
    "Rutor",
    "Megapeer",
    "TorrentBy",
    "Kinozal",
    "NNMClub",
    "Bitru",
    "Toloka",
    "Mazepa",
    "Rutracker",
    "Selezen",
    "Lostfilm",
    "Animelayer",
    "Anidub",
    "Anistar",
    "Anibelka",
    "Aniliberty",
    "Knaben",
    "Baibako",
    "Leproduction",
    "Viruseproject",
    "Anifilm",
    "Korsars",
    "Ultradox",
    "Rudub",
    "SubsPlease",
];

pub fn is_known_tracker(slug: &str) -> bool {
    KNOWN_TRACKER_SLUGS
        .iter()
        .any(|s| s.eq_ignore_ascii_case(slug))
}

fn sorted_slugs() -> Vec<&'static str> {
    let mut v = KNOWN_TRACKER_SLUGS.to_vec();
    v.sort();
    v
}

#[derive(Default)]
struct F {
    sensitive: bool,
    min: Option<i32>,
    max: Option<i32>,
    enum_values: Option<Vec<String>>,
}

fn field(key: &str, ty: &str, label: &str, description: Option<&str>, o: F) -> Value {
    json!({
        "key": key,
        "type": ty,
        "label": label,
        "description": description,
        "sensitive": o.sensitive,
        "min": o.min,
        "max": o.max,
        "enumValues": o.enum_values,
    })
}

fn fd(key: &str, ty: &str, label: &str, description: Option<&str>) -> Value {
    field(key, ty, label, description, F::default())
}

fn min(v: i32) -> F {
    F {
        min: Some(v),
        ..F::default()
    }
}

pub const MAX_FDB_LOG_LIMIT: i32 = 1_000_000;

fn fdb_log_limit() -> F {
    F {
        min: Some(0),
        max: Some(MAX_FDB_LOG_LIMIT),
        ..F::default()
    }
}

fn secret() -> F {
    F {
        sensitive: true,
        ..F::default()
    }
}

fn enums(v: &[&str]) -> F {
    F {
        enum_values: Some(v.iter().map(|s| s.to_string()).collect()),
        ..F::default()
    }
}

fn group(id: &str, title: &str, description: Option<&str>, fields: Vec<Value>) -> Value {
    json!({ "id": id, "title": title, "description": description, "fields": fields })
}

/// Only advertise an alias when the parser uses rq_host() for its requests.
pub(super) fn supports_alias(name: &str) -> bool {
    matches!(
        name,
        "Anibelka"
            | "Anifilm"
            | "Anistar"
            | "Korsars"
            | "Leproduction"
            | "Megapeer"
            | "NNMClub"
            | "Rudub"
            | "Rutor"
            | "Rutracker"
            | "SubsPlease"
            | "TorrentBy"
            | "Ultradox"
            | "Viruseproject"
    )
}

fn tracker_groups() -> Value {
    let defaults = AppOptions::default();
    let mut names = TRACKER_BLOCK_NAMES.to_vec();
    names.sort_by_key(|n| n.to_lowercase());
    let trackers: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let tracker = defaults.tracker(name).expect("known tracker block");
            let mut hosts = vec![tracker.host.as_str()];
            if name == "Kinozal" {
                hosts.push(crab_trackers_a::kinozal::ALTERNATE_HOST);
            }
            // The first suggestion is the built-in default. The editor also
            // accepts addresses outside this list.
            let mut fields = vec![field(
                "host",
                "url",
                "Адрес трекера",
                Some("Укажите адрес сайта без пути к странице. Перед сменой проверьте, кому будут отправлены данные входа."),
                enums(&hosts),
            )];
            if supports_alias(name) {
                fields.push(fd(
                    "alias",
                    "url",
                    "Зеркало для запросов",
                    Some("Оставьте поле пустым для запросов к основному сайту. Можно указать адрес зеркала с префиксом пути."),
                ));
            }
            if name == "Rutracker" {
                fields.push(fd(
                    "feedUrl",
                    "string",
                    "Адрес Atom-лент",
                    Some("Каталог лент разделов. По умолчанию для rutracker.org используется https://feed.rutracker.cc/atom/f. Пустая строка включает HTML."),
                ));
            } else if name == "Kinozal" {
                fields.push(fd(
                    "feedUrl",
                    "string",
                    "Адрес RSS-ленты",
                    Some("У обоих сайтов лента доступна по пути /rss.xml. Укажите адрес на том же сайте или оставьте поле пустым для HTML."),
                ));
            }
            fields.extend([
                fd("useproxy", "bool", "Use proxy", None),
                field("reqMinute", "int", "Запросов/мин", Some("-1 - отключить"), min(-1)),
                field("topicFetchAttempts", "int", "Попыток topic GET", Some("Rutracker: ретраи magnet/details за прогон (дефолт 5)"), min(1)),
                fd("log", "bool", "Лог парсера", Some("Data/log/{tracker}.log, default: true")),
                field("cookie", "password", "Cookie", Some("Статический cookie"), secret()),
                field("login.u", "password", "Login", None, secret()),
                field("login.p", "password", "Password", None, secret()),
            ]);
            json!({
                "id": name,
                "title": name,
                "description": Value::Null,
                "trackerSlug": name.to_lowercase(),
                "fields": fields
            })
        })
        .collect();
    json!({
        "id": "trackers",
        "title": "Трекеры",
        "description": "Выберите трекер, чтобы изменить адрес сайта и настройки парсера. Используйте только сайты, которым доверяете данные входа.",
        "trackers": trackers,
    })
}

/// Full schema object (`{ groups: [...] }`); null members are kept.
pub fn get() -> Value {
    let slugs = sorted_slugs();
    let groups = vec![
        group("server", "Сервер", Some("Прослушивание и ключи доступа"), vec![
            fd("listenip", "string", "IP прослушивания", Some("any или конкретный IP")),
            field("listenport", "int", "Порт", Some("1-65535"), F { min: Some(1), max: Some(65535), ..F::default() }),
            fd(
                "trustedProxies",
                "stringList",
                "Доверенные прокси (CIDR)",
                Some("Укажите IP или CIDR своих прокси, например 172.18.0.2. Loopback доверяется всегда."),
            ),
            field(
                "clientIpHeader",
                "select",
                "Заголовок IP от прокси",
                Some(concat!(
                    "Новые установки используют xff (X-Forwarded-For). ",
                    "Для X-Real-IP выберите x-real-ip, для CF-Connecting-IP выберите cloudflare. ",
                    "В старых файлах без этого поля действует автоопределение только на loopback.",
                )),
                enums(&["xff", "x-real-ip", "cloudflare"]),
            ),
            field("apikey", "password", "API ключ", Some("Пусто - без проверки"), secret()),
            field("devkey", "password", "Dev ключ", Some("Пароль входа в админ-панель; ключ для /dev/, /cron/, /jsondb из интернета и через туннель"), secret()),
            fd("web", "bool", "Веб-интерфейс", Some("Раздавать сайт и документацию из wwwroot/ (админ-панель включается отдельно: admin.enable)")),
        ]),
        group("api", "API и дубликаты", None, vec![
            fd("openstats", "bool", "Открытая статистика", None),
            fd("opensync", "bool", "Открытый sync", None),
            fd("syncRequireKey", "bool", "Sync только по ключу", Some("Отдавать /sync/* только клиентам с действующим ключом (раздел Клиенты → Ключи)")),
            field("syncClientStaleHours", "int", "Молчание клиента (ч)", Some("Сигнал здоровья, если известный клиент CrabIndex не приходил столько часов; 0 - выключить"), min(0)),
            fd("mergeduplicates", "bool", "Объединять дубликаты", None),
            fd("mergenumduplicates", "bool", "Объединять по номеру", Some("Серии и т.п.")),
        ]),
        group("sync", "Синхронизация", None, vec![
            fd("syncapi", "string", "Sync API URL", Some("URL удалённого инстанса")),
            field("synctrackers", "stringList", "Sync трекеры", Some("Трекеры для синхронизации с удалённым инстансом"), enums(&slugs)),
            field("disable_trackers", "stringList", "Отключённые трекеры", Some("Трекеры, которые не должны работать на этом инстансе"), enums(&slugs)),
            field("syncKey", "password", "Ключ sync", Some("Ключ, выданный сервером синхронизации на его странице Клиенты; уходит заголовком X-CrabIndex-Key"), secret()),
            fd("syncsport", "bool", "Sync sport", None),
            fd("syncspidr", "bool", "Sync spidr", None),
            field("timeSync", "int", "Интервал sync (мин)", None, min(1)),
            field("timeSyncSpidr", "int", "Интервал sync spidr (мин)", None, min(1)),
            field("timeSyncCheck", "int", "Сверка с syncapi (мин)", Some("Сравнение списка бакетов с сервером: недостающие докачиваются, лишние удаляются; 0 - выключить"), min(0)),
            field("saveCheckpointEveryNBatches", "int", "Sync checkpoint (батчей)", Some("При catch-up: сохранять masterDb каждые N батчей; 0 - только по таймеру (5 мин)"), min(0)),
            fd("autoFixData", "bool", "Авточистка данных", Some("После проверки данных (cron раз в неделю или кнопка «Проверить сейчас») сразу запускать «Исправить всё», если отчёт не пустой. Шаги и результат видны в разделе Обслуживание")),
            field("maxreadfile", "int", "Max read file", Some("Лимит чтения fdb"), min(1)),
            field("scanReadsPerSecond", "int", "Полные проходы: файлов/с", Some("Сколько шардов в секунду читают полные проходы по базе (индекс id, статистика, проверка данных, миграции). Бережёт диск с лимитом IOPS; 0 - без ограничения. Поиск не ограничивается"), min(0)),
        ]),
        group("logging", "Логирование", Some("Файлы в Data/log/ и уровни консоли (journalctl)"), vec![
            fd("logFdb", "bool", "Журнал изменений базы", Some("Data/log/fdb.*.log: строка на каждое изменение раздачи. Много записи на диск, включайте для отладки. По умолчанию выключен")),
            field("logFdbRetentionDays", "int", "Хранение fdb логов (дней)", Some("0 — без ограничения по сроку"), fdb_log_limit()),
            field("logFdbMaxSizeMb", "int", "Max размер fdb логов (MB)", Some("Старые файлы удаляются при превышении; 0 - без лимита. По умолчанию 1024"), fdb_log_limit()),
            field("logFdbMaxFiles", "int", "Max файлов fdb логов", Some("0 - без лимита"), fdb_log_limit()),
            fd("logParsers", "bool", "Лог парсеров", Some("Data/log/{tracker}.log, default: true")),
            field("logging.defaultLevel", "select", "Уровень консоли", Some("Минимальный уровень для journalctl"), enums(&["Trace", "Debug", "Information", "Warning", "Error", "Critical", "None"])),
            fd("logging.consoleTimestamp", "bool", "Время в консоли", Some("Дублировать timestamp в строке сообщения")),
            fd("logging.tracksConsoleDetail", "bool", "Подробный tracks в консоли", Some("false - только ошибки и итоги")),
            field("logging.cronSkipFastMs", "int", "Cron: быстрые 200 → Debug", Some("HTTP /cron/ быстрее N ms, 0 - логировать все"), min(0)),
            fd("logging.categories", "json", "Уровни по категориям", Some("JSON: tracks, sync, sync_spidr, cron, fdb, stats, parsers (None = выкл.)")),
            fd("logging.files", "bool", "Лог в файлы", Some("Data/log/app.log и sync.log: те же строки, что в консоли, после фильтра уровней. Видны в разделе Логи")),
            field("logging.fileMaxMb", "int", "Размер файла лога (MB)", Some("При превышении app.log переименовывается в app.1.log и начинается заново; 0 - без ротации"), min(0)),
            field("logging.syncFileMaxMb", "int", "Размер sync.log (MB)", Some("То же для sync.log, он подробнее (каждая страница и бакет), поэтому лимит больше; 0 - без ротации"), min(0)),
        ]),
        group("tracks", "Tracks (ffprobe)", None, vec![
            fd("tracks", "bool", "Включить tracks", Some("Сбор метаданных через tsuri")),
            fd("trackslog", "bool", "Лог tracks", Some("Data/log/tracks.log, default: true")),
            fd("trackscategory", "string", "Категория tracks", Some("Уникально для инстанса")),
            field("tracksdelay", "int", "Задержка tsuri (мс)", None, min(0)),
            field("tracksatempt", "int", "Попыток tracks", None, min(1)),
            field("tracksconcurrency", "int", "Параллельных анализов", Some("Глобальный лимит к tsuri"), min(1)),
            field("tracksffptimeout", "int", "Таймаут /ffp (сек)", Some("При sid > 0"), min(1)),
            field("tracksffptimeoutnosid", "int", "Таймаут /ffp без sid (сек)", Some("При sid == 0"), min(1)),
            field("tracksreadtimeout", "int", "Ожидание file_stats (сек)", Some("WaitTorrentReady"), min(1)),
            field("trackspeerwaittimeout", "int", "Проверка сидов (сек)", Some("До вызова /ffp"), min(1)),
            field("tracksffpretry", "int", "Доп. file id на попытку", Some("/ffp retry"), min(0)),
            field("tracksminbufferkb", "int", "Мин. буфер перед /ffp (KB)", None, min(0)),
            field("tracksorphansweepmin", "int", "Sweep сирот (мин)", Some("rem в trackscategory"), min(1)),
            field("tracksmod", "select", "Режим tracks", Some("0 - все, 1 - за сутки"), enums(&["0", "1"])),
            field("tracksinterval.task0", "int", "Tracks task0 (мин)", Some("Все задачи"), min(1)),
            field("tracksinterval.task1", "int", "Tracks task1 (мин)", Some("За сутки"), min(1)),
            fd("tsuri", "stringList", "TSURI", Some("URL сервисов ffprobe, по одному на строку")),
        ]),
        group("fdb", "FileDB", None, vec![
            field("fdbPathLevels", "int", "Уровни fdb", Some("1-4"), F { min: Some(1), max: Some(4), ..F::default() }),
            field(
                "timeStatsUpdate",
                "int",
                "Интервал между полными пересчётами статистики (мин)",
                Some("Укажите 1 минуту или больше. Значение -1 приостанавливает сбор статистики."),
                min(-1),
            ),
        ]),
        group("evercache", "Evercache", None, vec![
            fd("evercache.enable", "bool", "Включить", None),
            field("evercache.validHour", "int", "Valid hour", Some("0 - бессрочно"), min(0)),
            field("evercache.maxOpenWriteTask", "int", "Max open write", None, min(1)),
            field("evercache.dropCacheTake", "int", "Drop cache take", None, min(1)),
        ]),
        group("search", "Поиск (combined)", Some("Jackett JSON + Torznab combined search"), vec![
            field("search.mergeV1", "select", "Merge v1 (fuzzy)", Some("auto - только fuzzy; card без v1"), enums(&["false", "auto", "true"])),
            field("search.maxV1Pairs", "int", "Max v1 pairs", Some("При mergeV1=auto или true (fuzzy)"), min(1)),
            fd("search.v1Sort", "string", "V1 sort", Some("sid, pir, size…")),
            fd("search.stripTrailingYear", "bool", "Strip trailing year", Some("Fuzzy: запрос без года")),
            fd("search.stripSeasonEpisode", "bool", "Strip season/episode", Some("Fuzzy: запрос без SxxExx")),
            fd("search.skipSeasonEpisodeFilter", "bool", "Skip season/ep filter", Some("Не фильтровать season/ep на сервере")),
            fd("search.skipCatFilter", "bool", "Skip cat filter", Some("Не фильтровать cat/Category[] на сервере")),
        ]),
        group("alloha", "Alloha", Some("KP/IMDB/TMDB ID → title (API v2)"), vec![
            fd("alloha.enable", "bool", "Включить", Some("Резолв tt… / kp… / tmdb… через Alloha")),
            fd("alloha.baseUrl", "string", "Base URL", Some("https://apbugall.org")),
            field("alloha.token", "password", "Bearer token", Some("Authorization: Bearer …"), secret()),
            field("alloha.timeoutSeconds", "int", "Timeout (с)", None, min(1)),
            field("alloha.cacheHours", "int", "Cache (ч)", Some("Memory cache ID → titles"), min(0)),
            fd("alloha.filterByYear", "bool", "Filter by year", Some("Если клиент не передал year, ±1 от Alloha")),
        ]),
        group("torznab", "Torznab", Some("Torznab XML (Sonarr/Radarr/Prowlarr)"), vec![
            fd("torznab.enable", "bool", "Torznab XML", Some("/torznab/api и Torznab-алиасы")),
            fd("torznab.enrichTitles", "bool", "Enrich titles", Some("Озвучки в XML title")),
        ]),
        group("proxy", "Прокси", None, vec![
            fd("proxy.pattern", "string", "Pattern", Some("Regex для proxy")),
            fd("proxy.useAuth", "bool", "Use auth", None),
            fd("proxy.BypassOnLocal", "bool", "Bypass on local", None),
            field("proxy.username", "password", "Username", None, secret()),
            field("proxy.password", "password", "Password", None, secret()),
            fd("proxy.list", "stringList", "Proxy list", Some("ip:port или socks5://…")),
            fd("globalproxy", "json", "Global proxy", Some("JSON-массив ProxySettings")),
        ]),
        group("flaresolverr", "FlareSolverr", Some("Cloudflare bypass: отдельная сессия Chromium на хост (Rutracker, Kinozal)"), vec![
            fd("flaresolverr.enable", "bool", "Включить", Some("Ходить на CF-хосты через браузер")),
            fd("flaresolverr.url", "string", "URL", Some("http://127.0.0.1:8191/v1 или http://flaresolverr:8191/v1")),
            fd("flaresolverr.crawlUrl", "string", "Crawl URL", Some("Второй FlareSolverr для ParseAll/UpdateTasks. Пусто - тот же url")),
            field("flaresolverr.maxTimeoutMs", "int", "Таймаут (мс)", Some("Первая страница / challenge+retry (~5 мин)"), min(1000)),
            field("flaresolverr.sessionIdleMinutes", "int", "Idle сессии (мин)", Some("Закрыть Chromium после простоя (дефолт 30). При закрытии сессии Chrome завершается целиком и уносит процессы-сироты после упавших вкладок; keep-alive cron держит нужные сессии тёплыми"), min(0)),
            field("flaresolverr.maxSessions", "int", "Максимум браузеров", Some("На каждый URL FlareSolverr, по умолчанию 2. Перед созданием нового браузера закрывается самая давно использованная сессия. Браузерные запросы выполняются по одному на экземпляр"), min(1)),
            field("flaresolverr.browserTimeoutRetries", "int", "Retry на timeout", Some("Same-session retry до recycle (дефолт 1)"), min(0)),
            field("flaresolverr.recycleAfterTimeouts", "int", "Recycle после N timeout", Some("Destroy сессии после N подряд browser timeout (дефолт 3)"), min(1)),
            field("flaresolverr.guardedHours", "int", "Guarded hours", Some("Сколько помнить CF на хосте"), min(1)),
            field("flaresolverr.recheckMinutes", "int", "Recheck (мин)", Some("Как часто пробовать обычный GET"), min(1)),
            fd(
                "flaresolverr.backoff",
                "bool",
                "Пауза при отказах",
                Some("Браузер делает паузу для сайта после трёх тайм-аутов подряд или если за 30 минут успешны не более 25% из как минимум 8 запросов. Первая пауза длится backoffMinutes. Каждая неудачная проба удваивает паузу до backoffMaxMinutes. cffetch продолжает работать."),
            ),
            field("flaresolverr.backoffMinutes", "int", "Первая пауза (мин)", None, min(1)),
            field("flaresolverr.backoffMaxMinutes", "int", "Максимальная пауза (мин)", None, min(1)),
        ]),
        group("cffetch", "cffetch", Some("Дополнительный сервис на порту 8192. Если он недоступен, отключите его и оставьте FlareSolverr."), vec![
            fd("cffetch.enable", "bool", "Включить", Some("После solve ходить без page.goto")),
            fd("cffetch.url", "string", "URL", Some("http://127.0.0.1:8192/fetch")),
            fd("cffetch.impersonate", "string", "Impersonate", Some("chrome136, не старше Chromium FlareSolverr")),
            field("cffetch.timeoutSeconds", "int", "Таймаут (с)", Some("Таймаут помощника"), min(5)),
            field("cffetch.maxConcurrent", "int", "Одновременно", Some("Без лимита будет 429 трекера"), min(1)),
            field("cffetch.clearanceMinutes", "int", "Cookie (мин)", Some("Потом отказ уводит на браузер"), min(0)),
            fd("cffetch.proxy", "string", "SOCKS", Some("socks5://127.0.0.1:20001 как PROXY_URL у FlareSolverr")),
        ]),
        group("admin", "Админ-панель", Some("Вход: {path}?{token}, затем пароль (devkey). После смены пути или токена откройте новый адрес"), vec![
            fd("admin.enable", "bool", "Включить", Some("false - панель недоступна (404)")),
            fd("admin.path", "string", "Путь", Some("Один сегмент [a-z0-9_-], 2-32 символа, например /admin")),
            field("admin.token", "password", "Токен входа", Some("[A-Za-z0-9], 12-64 символа; генерируется при первом запуске"), secret()),
            field("admin.sessionHours", "int", "Сессия (ч)", Some("Время жизни сессии после входа"), F { min: Some(1), max: Some(8760), ..F::default() }),
        ]),
        group("notify", "Уведомления", Some("Сигналы карточки «Здоровье» (обзор): Telegram и/или вебхук. Пустые поля - канал выключен"), vec![
            fd("notify.enable", "bool", "Включить", Some("Отправлять новые и закрытые сигналы")),
            field("notify.telegramToken", "password", "Telegram: токен бота", Some("От @BotFather, вида 123456:ABC…"), secret()),
            fd("notify.telegramChatId", "string", "Telegram: chat id", Some("Id чата или канала, куда пишет бот (узнать: @userinfobot)")),
            field("notify.webhookUrl", "password", "Вебхук (URL)", Some("POST JSON {host, at, new, resolved, active}"), secret()),
            field("notify.cooldownMinutes", "int", "Пауза повтора (мин)", Some("Один и тот же сигнал не повторяется чаще"), min(0)),
        ]),
        group("waf", "WAF", Some("Фильтр запросов: встроенные домены → whitelist → blacklist/баны → домены → User-Agent → ловушки → rate limit. Списки и баны - в разделе WAF (Data/waf.json)"), vec![
            fd("waf.enable", "bool", "Включить", Some("false - запросы не блокируются (статистика ведётся при logRequests)")),
            fd("waf.logRequests", "bool", "Журнал запросов", Some("Журнал и статистика в памяти, сбрасываются при перезапуске")),
            field("waf.historySize", "int", "Размер журнала", Some("Последних запросов в памяти"), F { min: Some(0), max: Some(MAX_WAF_HISTORY), ..F::default() }),
            fd("waf.whitelistLan", "bool", "LAN без ограничений", Some("LAN/loopback никогда не ограничиваются и не банятся (loopback - всегда)")),
            fd("waf.rateLimit.enable", "bool", "Rate limit", None),
            field(
                "waf.rateLimit.perMinute",
                "int",
                "Запросов в минуту",
                Some("За скользящую минуту с IPv4-адреса или подсети IPv6 /64. Превышение даёт 429 и бан."),
                min(1),
            ),
            field("waf.rateLimit.banMinutes", "int", "Бан за превышение (мин)", Some("Также бан за User-Agent"), min(1)),
            fd("waf.trapPaths", "stringList", "Ловушки", Some("Префиксы путей (без учёта регистра): 404 и бан, например /.env, /wp-admin")),
            field("waf.trapBanMinutes", "int", "Бан за ловушку (мин)", None, min(1)),
            fd("waf.blockUserAgents", "stringList", "Блок User-Agent", Some("Regex без учёта регистра, по одному на строку: sqlmap, nikto, masscan")),
            fd(
                "waf.domainAllowlistOnly",
                "bool",
                "Только разрешённые домены",
                Some(concat!(
                    "Пропускает свой домен, разрешённые домены и запросы без Origin/Referer. ",
                    "Запрет домена имеет приоритет. Остальные проверки WAF сохраняются.",
                )),
            ),
        ]),
        tracker_groups(),
    ];
    json!({ "groups": groups })
}

/// Upper bound of `waf.historySize`.
pub const MAX_WAF_HISTORY: i32 = 100_000;

fn validate_waf(
    w: &crab_core::config::WafSettings,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    if !(0..=MAX_WAF_HISTORY).contains(&w.historySize) {
        errors.push(format!(
            "waf.historySize: значение должно быть от 0 до {MAX_WAF_HISTORY}"
        ));
    }
    if w.rateLimit.perMinute < 1 {
        errors.push("waf.rateLimit.perMinute: должно быть ≥ 1".into());
    }
    if w.rateLimit.banMinutes < 1 {
        errors.push("waf.rateLimit.banMinutes: должно быть ≥ 1".into());
    }
    if w.trapBanMinutes < 1 {
        errors.push("waf.trapBanMinutes: должно быть ≥ 1".into());
    }
    for p in &w.blockUserAgents {
        if p.trim().is_empty() {
            errors.push("waf.blockUserAgents: пустой regex".into());
        } else if let Err(e) = regex::RegexBuilder::new(p)
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
        {
            let first = e
                .to_string()
                .lines()
                .last()
                .unwrap_or("")
                .trim()
                .to_string();
            errors.push(format!(
                "waf.blockUserAgents: некорректный regex «{p}»: {first}"
            ));
        }
    }
    for p in &w.trapPaths {
        if !p.trim().is_empty() && !p.trim().starts_with('/') {
            warnings.push(format!("waf.trapPaths: «{p}» должен начинаться с /"));
        }
    }
    if w.domainAllowlistOnly && crate::waf::WAF.domain_whitelist_len(chrono::Utc::now()) == 0 {
        warnings.push("waf.domainAllowlistOnly: белый список доменов пуст - браузерные запросы с других сайтов получат 403 (WAF → Правила → Домены)".into());
    }
}

fn valid_log_level(v: &str) -> bool {
    let v = v.trim();
    [
        "trace",
        "debug",
        "information",
        "warning",
        "error",
        "critical",
        "none",
    ]
    .contains(&v.to_ascii_lowercase().as_str())
        || v.parse::<i64>().is_ok()
}

fn validate_tracker_list(list: Option<&[String]>, field: &str, warnings: &mut Vec<String>) {
    for item in list.unwrap_or(&[]) {
        if item.trim().is_empty() {
            continue;
        }
        if !is_known_tracker(item) {
            warnings.push(format!("{field}: неизвестный трекер «{item}»"));
        }
    }
}

fn valid_tracker_address(value: &str, allow_path: bool) -> bool {
    // URL parsers repair some malformed inputs (e.g. https:///host). The
    // original string also has to be usable by parsers that append paths.
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || (!allow_path && rest.trim_end_matches('/').contains('/'))
        || value.contains(['\\', '?', '#'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    url::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https") && url.has_host() && url.port() != Some(0)
    })
}

fn validate_tracker_addresses(current: &AppOptions, next: &AppOptions, errors: &mut Vec<String>) {
    // Existing installations can have blank hosts (disabled parsers) or
    // legacy worker URLs. They must still be able to save unrelated changes.
    for name in TRACKER_BLOCK_NAMES {
        let before = current.tracker(name).expect("known tracker block");
        let tracker = next.tracker(name).expect("known tracker block");
        if tracker.host != before.host && !valid_tracker_address(&tracker.host, false) {
            errors.push(format!(
                "{name}.host: укажите адрес с http:// или https:// без пути, параметров и данных входа"
            ));
        }
        if supports_alias(name)
            && tracker.alias != before.alias
            && tracker
                .alias
                .as_deref()
                .is_some_and(|alias| !alias.is_empty() && !valid_tracker_address(alias, true))
        {
            errors.push(format!(
                "{name}.alias: укажите HTTP(S)-адрес без параметров и данных входа или очистите поле"
            ));
        }
    }
}

/// Model-level validation; appends messages to `errors` / `warnings`.
pub fn validate_against_schema(
    c: &AppOptions,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    if let Err(message) = crab_core::config::listen_addr(&c.listenip, c.listenport) {
        errors.push(message.to_owned());
    }
    let mut err = |cond: bool, msg: &str| {
        if cond {
            errors.push(msg.to_string());
        }
    };

    err(
        c.tracksmod != 0 && c.tracksmod != 1,
        "tracksmod: допустимы только 0 или 1",
    );
    err(c.timeSync < 1, "timeSync: должно быть ≥ 1");
    err(
        c.saveCheckpointEveryNBatches < 0,
        "saveCheckpointEveryNBatches: не может быть отрицательным",
    );
    err(
        c.timeStatsUpdate != -1 && c.timeStatsUpdate < 1,
        "timeStatsUpdate: укажите -1 для паузы или интервал от 1 минуты",
    );
    err(c.maxreadfile < 1, "maxreadfile: должно быть ≥ 1");
    if c.fdbPathLevels < 1 || c.fdbPathLevels > 4 {
        warnings.push("fdbPathLevels: рекомендуется 1-4".into());
    }
    for (field, value) in [
        ("logFdbRetentionDays", c.logFdbRetentionDays),
        ("logFdbMaxSizeMb", c.logFdbMaxSizeMb),
        ("logFdbMaxFiles", c.logFdbMaxFiles),
    ] {
        err(
            !(0..=MAX_FDB_LOG_LIMIT).contains(&value),
            &format!("{field}: значение должно быть от 0 до {MAX_FDB_LOG_LIMIT}"),
        );
    }
    err(
        c.tracksdelay < 0,
        "tracksdelay: не может быть отрицательным",
    );
    err(c.tracksatempt < 1, "tracksatempt: должно быть ≥ 1");
    err(
        c.tracksconcurrency < 1,
        "tracksconcurrency: должно быть ≥ 1",
    );
    err(c.tracksffptimeout < 1, "tracksffptimeout: должно быть ≥ 1");
    err(
        c.tracksffptimeoutnosid < 1,
        "tracksffptimeoutnosid: должно быть ≥ 1",
    );
    err(
        c.tracksreadtimeout < 1,
        "tracksreadtimeout: должно быть ≥ 1",
    );
    err(
        c.trackspeerwaittimeout < 1,
        "trackspeerwaittimeout: должно быть ≥ 1",
    );
    err(
        c.tracksffpretry < 0,
        "tracksffpretry: не может быть отрицательным",
    );
    err(
        c.tracksminbufferkb < 0,
        "tracksminbufferkb: не может быть отрицательным",
    );
    err(
        c.tracksorphansweepmin < 1,
        "tracksorphansweepmin: должно быть ≥ 1",
    );

    validate_tracker_list(c.synctrackers.as_deref(), "synctrackers", warnings);
    validate_tracker_list(Some(&c.disable_trackers), "disable_trackers", warnings);
    validate_tracker_addresses(&crab_core::conf(), c, errors);
    if c.Kinozal.feedUrl.is_some() && crab_trackers_a::kinozal::feed_url(&c.Kinozal).is_err() {
        errors.push(
            "Kinozal.feedUrl: укажите публичный URL с той же схемой, доменом и портом, что у Kinozal.host".into(),
        );
    }

    for uri in &c.tsuri {
        if uri.trim().is_empty() {
            continue;
        }
        let ok = url::Url::parse(uri)
            .map(|u| u.scheme() == "http" || u.scheme() == "https")
            .unwrap_or(false);
        if !ok {
            warnings.push(format!("tsuri: некорректный URL «{uri}»"));
        }
    }

    let mv = c.search.mergeV1.to_lowercase();
    if mv != "auto" && mv != "true" && mv != "false" {
        errors.push("search.mergeV1: допустимы auto, true, false".into());
    }

    if c.logging.cronSkipFastMs < 0 {
        errors.push("logging.cronSkipFastMs: не может быть отрицательным".into());
    }
    if !c.logging.defaultLevel.trim().is_empty() && !valid_log_level(&c.logging.defaultLevel) {
        warnings.push("logging.defaultLevel: ожидается Trace, Debug, Information, Warning, Error, Critical или None".into());
    }

    if c.evercache.validHour < 0 {
        errors.push("evercache.validHour: не может быть отрицательным".into());
    }
    if c.evercache.maxOpenWriteTask < 1 {
        errors.push("evercache.maxOpenWriteTask: должно быть ≥ 1".into());
    }

    if let Err(e) = crab_core::config::normalize_admin_path(&c.admin.path) {
        errors.push(e);
    }
    if c.admin.token.is_empty() {
        warnings.push(
            "admin.token: пусто - панель недоступна до перезапуска (токен будет сгенерирован)"
                .into(),
        );
    } else if !crab_core::config::is_valid_admin_token(&c.admin.token) {
        errors.push("admin.token: допустимы только A-Z, a-z, 0-9, длина 12-64".into());
    }
    if !(1..=8760).contains(&c.admin.sessionHours) {
        errors.push("admin.sessionHours: значение должно быть от 1 до 8760".into());
    }

    for entry in &c.trustedProxies {
        let t = entry.trim();
        if !t.is_empty() && crate::waf::net::IpNet::parse(t).is_none() {
            errors.push(format!("trustedProxies: некорректный IP/CIDR «{t}»"));
        }
    }
    let ip_hdr = c
        .clientIpHeader
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !ip_hdr.is_empty() && !matches!(ip_hdr.as_str(), "xff" | "x-real-ip" | "cloudflare") {
        errors.push("clientIpHeader: допустимы xff, x-real-ip или cloudflare".into());
    }

    validate_waf(&c.waf, errors, warnings);

    if c.TracksInterval.task0 < 1 {
        errors.push("tracksinterval.task0: должно быть ≥ 1".into());
    }
    if c.TracksInterval.task1 < 1 {
        errors.push("tracksinterval.task1: должно быть ≥ 1".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_pause_and_journal_limits_match_the_runtime() {
        let mut c = AppOptions {
            timeStatsUpdate: -1,
            logFdbMaxSizeMb: MAX_FDB_LOG_LIMIT,
            ..AppOptions::default()
        };
        let mut errors = Vec::new();
        validate_against_schema(&c, &mut errors, &mut Vec::new());
        assert!(errors.is_empty(), "{errors:?}");

        c.timeStatsUpdate = 0;
        c.logFdbRetentionDays = -1;
        c.logFdbMaxSizeMb = MAX_FDB_LOG_LIMIT + 1;
        c.logFdbMaxFiles = -1;
        validate_against_schema(&c, &mut errors, &mut Vec::new());
        assert_eq!(errors.len(), 4);
        for field in [
            "timeStatsUpdate",
            "logFdbRetentionDays",
            "logFdbMaxSizeMb",
            "logFdbMaxFiles",
        ] {
            assert!(errors.iter().any(|e| e.starts_with(field)), "{errors:?}");
        }
    }

    #[test]
    fn admin_group_and_rules() {
        let s = get();
        let g = s["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == "admin")
            .unwrap()
            .clone();
        let keys: Vec<&str> = g["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["key"].as_str().unwrap())
            .collect();
        assert_eq!(
            keys,
            [
                "admin.enable",
                "admin.path",
                "admin.token",
                "admin.sessionHours"
            ]
        );
        assert_eq!(g["fields"][2]["sensitive"], true);

        let mut c = AppOptions::default();
        c.admin.path = "/api".into();
        c.admin.token = "bad token!".into();
        c.admin.sessionHours = 0;
        let (mut e, mut w) = (vec![], vec![]);
        validate_against_schema(&c, &mut e, &mut w);
        assert_eq!(e.len(), 3, "{e:?}");
        assert!(e[0].starts_with("admin.path"));
        let (mut e, mut w) = (vec![], vec![]);
        validate_against_schema(&AppOptions::default(), &mut e, &mut w);
        assert!(e.is_empty());
        assert!(w[0].starts_with("admin.token"));
    }

    #[test]
    fn waf_group_and_rules() {
        let s = get();
        let g = s["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == "waf")
            .unwrap()
            .clone();
        let keys: Vec<&str> = g["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["key"].as_str().unwrap())
            .collect();
        assert!(keys.contains(&"waf.rateLimit.perMinute") && keys.contains(&"waf.blockUserAgents"));

        let mut c = AppOptions::default();
        c.admin.token = "Z0mt0N7r2hoUM2TuOk".into();
        c.waf.rateLimit.perMinute = 0;
        c.waf.rateLimit.banMinutes = 0;
        c.waf.trapBanMinutes = 0;
        c.waf.historySize = -1;
        c.waf.blockUserAgents = vec!["sqlmap".into(), "(unclosed".into(), " ".into()];
        c.waf.trapPaths = vec!["wp-admin".into()];
        let (mut e, mut w) = (vec![], vec![]);
        validate_against_schema(&c, &mut e, &mut w);
        assert_eq!(e.len(), 6, "{e:?}");
        assert!(e[0].starts_with("waf.historySize"));
        assert!(e[1].starts_with("waf.rateLimit.perMinute"));
        assert!(
            e[4].starts_with("waf.blockUserAgents: некорректный regex «(unclosed»"),
            "{e:?}"
        );
        assert_eq!(w, vec!["waf.trapPaths: «wp-admin» должен начинаться с /"]);
    }

    #[test]
    fn schema_shape() {
        let s = get();
        let groups = s["groups"].as_array().unwrap();
        assert_eq!(groups[0]["id"], "server");
        assert!(groups[1]["description"].is_null());
        assert!(groups[0]["fields"][0]
            .as_object()
            .unwrap()
            .contains_key("min"));
        assert_eq!(groups[0]["fields"][1]["max"], 65535);
        let trackers = groups.last().unwrap()["trackers"].as_array().unwrap();
        assert_eq!(trackers.len(), 25);
        assert_eq!(trackers[0]["id"], "Anibelka");
        assert_eq!(trackers[15]["trackerSlug"], "nnmclub");
        assert_eq!(groups[2]["fields"][1]["enumValues"][0], "anibelka");
    }

    #[test]
    fn all_trackers_offer_their_default_address_and_kinozal_offers_both_sites() {
        let defaults = AppOptions::default();
        let group = tracker_groups();
        for tracker in group["trackers"].as_array().unwrap() {
            let name = tracker["id"].as_str().unwrap();
            let fields = tracker["fields"].as_array().unwrap();
            let host = &fields[0];
            assert_eq!(host["key"], "host");
            assert_eq!(host["type"], "url");
            assert_eq!(host["enumValues"][0], defaults.tracker(name).unwrap().host);
            if name == "Kinozal" {
                assert_eq!(
                    host["enumValues"],
                    json!(["https://kinozal.guru", "https://kinozal.jumpingcrab.com"])
                );
                assert_eq!(fields[1]["key"], "feedUrl");
            }
            assert_eq!(
                fields.iter().any(|f| f["key"] == "alias"),
                supports_alias(name)
            );
        }
        assert!(supports_alias("Rutor"));
        assert!(supports_alias("Rutracker"));
        assert!(!supports_alias("Kinozal"));
        assert!(!supports_alias("Toloka"));
    }

    #[test]
    fn unchanged_legacy_addresses_do_not_block_unrelated_edits() {
        let mut current = AppOptions::default();
        current.Mazepa.host.clear();
        current.Rutor.alias = Some("https://worker.test/source?path=/".into());
        let mut next = current.clone();
        next.Kinozal.host = crab_trackers_a::kinozal::ALTERNATE_HOST.into();
        let mut errors = Vec::new();
        validate_tracker_addresses(&current, &next, &mut errors);
        assert!(errors.is_empty());
        next.Rutor.alias = Some("https://worker.test/new?path=/".into());
        validate_tracker_addresses(&current, &next, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("Rutor.alias:"));
    }

    #[test]
    fn tracker_address_rules_allow_ports_and_mirror_prefixes() {
        for value in [
            "https://site.test",
            "http://localhost:9118/",
            "https://[::1]:8443",
        ] {
            assert!(valid_tracker_address(value, false), "{value}");
        }
        assert!(valid_tracker_address("https://worker.test/source", true));
        assert!(!valid_tracker_address("https://site.test/login.php", false));
        for value in [
            "",
            "site.test",
            "file:///etc/passwd",
            "ftp://site.test",
            "https:site.test",
            "https:///site.test",
            "https://site.test:0",
            "https://site.test:70000",
            "https://user:pass@site.test",
            "https://@site.test",
            "https://site.test/details.php?id=2168208",
            "https://site.test#frag",
            "https://site.test/\n",
            "https://site.test\\more",
        ] {
            assert!(!valid_tracker_address(value, false), "{value}");
            assert!(!valid_tracker_address(value, true), "{value}");
        }
    }

    #[test]
    fn kinozal_feed_must_use_the_configured_site() {
        let mut c = AppOptions::default();
        c.Kinozal.feedUrl = Some("https://elsewhere.test/feed".into());
        let mut errors = Vec::new();
        validate_against_schema(&c, &mut errors, &mut Vec::new());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("Kinozal.feedUrl"));

        for value in ["", "https://kinozal.guru/rss.xml"] {
            c.Kinozal.feedUrl = Some(value.into());
            errors.clear();
            validate_against_schema(&c, &mut errors, &mut Vec::new());
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    #[test]
    fn defaults_are_valid() {
        let (mut e, mut w) = (vec![], vec![]);
        let mut c = AppOptions::default();
        c.admin.token = "Z0mt0N7r2hoUM2TuOk".into();
        validate_against_schema(&c, &mut e, &mut w);
        assert!(e.is_empty(), "{e:?}");
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn detects_errors_and_warnings() {
        let mut c = AppOptions::default();
        c.tracksmod = 3;
        c.listenip = "nope".into();
        c.disable_trackers = vec!["foo".into(), "Rutor".into()];
        c.search.mergeV1 = "maybe".into();
        c.tsuri = vec!["ftp://x".into()];
        c.admin.token = "Z0mt0N7r2hoUM2TuOk".into();
        let (mut e, mut w) = (vec![], vec![]);
        validate_against_schema(&c, &mut e, &mut w);
        assert_eq!(
            e,
            vec![
                "listenip: ожидается 'any' или корректный IP-адрес",
                "tracksmod: допустимы только 0 или 1",
                "search.mergeV1: допустимы auto, true, false"
            ]
        );
        assert_eq!(
            w,
            vec![
                "disable_trackers: неизвестный трекер «foo»",
                "tsuri: некорректный URL «ftp://x»"
            ]
        );
    }
}
