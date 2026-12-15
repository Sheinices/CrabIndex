// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Self-update from GitHub releases, driven from the admin panel.
//!
//! `check` reads the cached GitHub release. A worker refreshes it every three hours.
//! `apply` downloads this platform's archive, verifies it against the release `SHA256SUMS`,
//! swaps the binary, `wwwroot/` and the `Data/` templates in place, then requests a graceful
//! shutdown with exit code [`RESTART_EXIT_CODE`] so systemd (`Restart=on-failure`) starts the
//! new version. Only offered on Linux under systemd with a writable install directory;
//! Docker and manual runs get instructions instead.

use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crab_core::log::{self, cat};

use crate::version;

pub const REPO: &str = "sheinices/crabindex";
/// Exit code after a successful update; any non-zero code makes systemd restart the unit.
pub const RESTART_EXIT_CODE: i32 = 75;
const CHECK_TTL: Duration = Duration::from_secs(6 * 3600);
const MAX_ARCHIVE_BYTES: usize = 300 * 1024 * 1024;
const DATA_FILES: [&str; 4] = ["example.yaml", "example.conf", "crontab", "run-job.sh"];

static RESTART: AtomicBool = AtomicBool::new(false);
static CACHE: Lazy<Mutex<Option<(Instant, Release)>>> = Lazy::new(|| Mutex::new(None));
static CHECK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static STATE: Lazy<Mutex<State>> = Lazy::new(|| Mutex::new(State::default()));

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub tag: String,
    pub version: String,
    pub name: String,
    pub published_at: Option<DateTime<Utc>>,
    pub notes: String,
    pub url: String,
    pub assets: Vec<Asset>,
    pub checked_at: DateTime<Utc>,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    /// idle | downloading | verifying | installing | restarting | error
    pub stage: String,
    pub message: String,
    pub target: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            stage: "idle".into(),
            message: String::new(),
            target: None,
            started_at: None,
            downloaded_bytes: 0,
            total_bytes: 0,
        }
    }
}

impl State {
    fn start(&mut self, version: &str, archive: &Asset) -> Result<(), String> {
        if !matches!(self.stage.as_str(), "idle" | "error") {
            return Err("Обновление уже выполняется".into());
        }
        *self = Self {
            stage: "downloading".into(),
            message: format!("Загрузка {}", archive.name),
            target: Some(version.into()),
            started_at: Some(Utc::now()),
            downloaded_bytes: 0,
            total_bytes: archive.size,
        };
        Ok(())
    }
}

/// Set once an update is installed; `main` then exits with [`RESTART_EXIT_CODE`].
pub fn restart_requested() -> bool {
    RESTART.load(Ordering::SeqCst)
}

/// Version without the `+sha` build suffix.
pub fn current_version() -> String {
    version::VERSION
        .split('+')
        .next()
        .unwrap_or(version::VERSION)
        .to_string()
}

/// `1.2.3`, `v1.2.3-next` → (1, 2, 3). Pre-release suffixes are ignored: a `-next` build of
/// the latest tag is newer than the tag itself, so only the numeric part is compared.
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let version = s.trim();
    let version = version.strip_prefix('v').unwrap_or(version);
    let mut parts = version.split(['-', '+']).next()?.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Release archive for this build, `None` where self-update is not offered.
pub fn asset_name() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("crabindex-linux-x86_64.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("crabindex-linux-arm64.tar.gz")
    } else {
        None
    }
}

/// Install directory when this process can update itself, otherwise the reason (for the UI).
pub fn self_update_support() -> Result<PathBuf, String> {
    if asset_name().is_none() {
        return Err("Автообновление работает только на Linux (x86_64, arm64). Скачайте новую версию со страницы релиза и замените файлы вручную.".into());
    }
    if Path::new("/.dockerenv").exists() || std::env::var_os("CRABINDEX_DOCKER").is_some() {
        return Err("CrabIndex работает в Docker: обновите образ (docker compose pull && docker compose up -d).".into());
    }
    if std::env::var_os("INVOCATION_ID").is_none() {
        return Err("CrabIndex запущен не как служба systemd: после обновления его некому перезапустить. Обновите установщиком: sudo bash install.sh --update".into());
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("не удалось определить путь к программе: {e}"))?;
    if exe.file_name().and_then(|name| name.to_str()) != Some("crabindex") {
        return Err(
            "Имя запущенной программы отличается от crabindex. Обновите службу вручную.".into(),
        );
    }
    let dir = exe
        .parent()
        .map(Path::to_path_buf)
        .ok_or("не удалось определить каталог программы")?;
    for path in [&dir, &dir.join("Data")] {
        let probe = path.join(format!(".update-write-test-{:016x}", rand::random::<u64>()));
        std::fs::File::create_new(&probe).map_err(|_| {
            format!(
                "Нет прав на запись в {}. Обновите установщиком (sudo bash install.sh --update).",
                path.display()
            )
        })?;
        let _ = std::fs::remove_file(&probe);
    }
    Ok(dir)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(format!("CrabIndex/{}", current_version()))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn parse_release(v: &Value) -> Option<Release> {
    let tag = v.get("tag_name")?.as_str()?.to_string();
    let assets = v
        .get("assets")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    Some(Asset {
                        name: x.get("name")?.as_str()?.to_string(),
                        url: x.get("browser_download_url")?.as_str()?.to_string(),
                        size: x.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        name: v
            .get("name")
            .and_then(|s| s.as_str())
            .unwrap_or(&tag)
            .to_string(),
        published_at: v
            .get("published_at")
            .and_then(|s| s.as_str())
            .and_then(|s| s.parse().ok()),
        notes: v
            .get("body")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        url: v
            .get("html_url")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        tag,
        assets,
        checked_at: Utc::now(),
    })
}

async fn latest_release(force: bool) -> Result<Release, String> {
    // Simultaneous checks (menu, page, worker) must not overwrite a newer response.
    let requested = Instant::now();
    let _guard = CHECK_LOCK.lock().await;
    if let Some((at, r)) = CACHE.lock().as_ref() {
        if *at >= requested || (!force && at.elapsed() < CHECK_TTL) {
            return Ok(r.clone());
        }
    }
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let resp = client()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("GitHub недоступен: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub ответил {}", resp.status().as_u16()));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| format!("неверный ответ GitHub: {e}"))?;
    let r = parse_release(&v).ok_or("в ответе GitHub нет релиза")?;
    if parse_version(&r.version).is_none() {
        return Err("GitHub вернул некорректную версию релиза".into());
    }
    *CACHE.lock() = Some((Instant::now(), r.clone()));
    Ok(r)
}

/// The panel polls process state during an install, without probing disk or contacting GitHub.
pub fn status() -> Value {
    json!({ "current": current_version(), "state": STATE.lock().clone() })
}

fn release_assets<'a>(
    release: &'a Release,
    name: &str,
    target: Option<&str>,
) -> Result<(&'a Asset, &'a Asset), String> {
    if target.is_some_and(|version| version != release.version) {
        return Err("На GitHub изменился последний релиз. Нажмите «Проверить сейчас» и подтвердите новую версию.".into());
    }
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .ok_or("в релизе нет архива для этой платформы")?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .ok_or("в релизе нет SHA256SUMS, обновление без проверки не выполняется")?;
    if asset.size > MAX_ARCHIVE_BYTES as u64 {
        return Err("Архив слишком большой для обновления из панели".into());
    }
    Ok((asset, sums))
}

/// `GET {admin}/api/update[?force=1]`
pub async fn check(force: bool) -> Value {
    let current = current_version();
    let result = latest_release(force).await;
    let state = STATE.lock().clone();
    match result {
        Ok(r) => {
            let available = is_newer(&r.version, &current);
            let support = self_update_support().and_then(|_| {
                let name = asset_name().ok_or("нет архива для этой платформы")?;
                release_assets(&r, name, None).map(|(asset, _)| asset)
            });
            json!({
                "current": current,
                "latest": r,
                "available": available,
                "canSelfUpdate": support.is_ok(),
                "reason": support.as_ref().err(),
                "asset": support.ok(),
                "state": state,
            })
        }
        Err(e) => {
            json!({ "current": current, "latest": null, "available": false, "error": e, "canSelfUpdate": false, "state": state })
        }
    }
}

fn set_state(stage: &str, message: impl Into<String>) {
    let mut s = STATE.lock();
    s.stage = stage.to_string();
    s.message = message.into();
}

/// `POST {admin}/api/update/apply[?target=...]`. Older panels omit the confirmed version.
pub async fn apply(target: Option<&str>) -> Result<Value, String> {
    let dir = self_update_support()?;
    let release = latest_release(true).await?;
    let current = current_version();
    if !is_newer(&release.version, &current) {
        return Err(format!("Установлена актуальная версия {current}"));
    }
    let name = asset_name().ok_or("нет архива для этой платформы")?;
    let (asset, sums) = release_assets(&release, name, target)?;
    let (asset, sums) = (asset.clone(), sums.clone());
    STATE.lock().start(&release.version, &asset)?;
    log::warn(
        cat::HOST,
        format!(
            "update: {current} -> {} started from the admin panel",
            release.version
        ),
    );
    let version = release.version.clone();
    tokio::spawn(async move {
        match run(dir, asset, sums, &version).await {
            Ok(()) => {
                set_state(
                    "restarting",
                    format!("Версия {version} установлена, перезапуск"),
                );
                log::warn(
                    cat::HOST,
                    format!("update: {version} installed, restarting"),
                );
                tokio::time::sleep(Duration::from_millis(1500)).await;
                RESTART.store(true, Ordering::SeqCst);
                crab_core::trackers::app_stopping().cancel();
            }
            Err(e) => {
                log::error(cat::HOST, format!("update failed: {e}"));
                set_state("error", e);
            }
        }
    });
    Ok(json!({ "ok": true, "target": release.version }))
}

fn is_allowed_download_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    host == "github.com" || host.ends_with(".githubusercontent.com")
}

async fn download(url: &str, on_progress: impl Fn(u64)) -> Result<Vec<u8>, String> {
    if !is_allowed_download_url(url) {
        return Err(format!("недопустимый URL загрузки: {url}"));
    }
    let mut resp = client()
        .get(url)
        .send()
        .await
        .map_err(|e| format!("загрузка {url}: {e}"))?;
    if !is_allowed_download_url(resp.url().as_str()) {
        return Err(format!(
            "редирект загрузки на недоверенный хост: {}",
            resp.url()
        ));
    }
    if !resp.status().is_success() {
        return Err(format!("загрузка {url}: HTTP {}", resp.status().as_u16()));
    }
    if let Some(len) = resp.content_length() {
        if len > MAX_ARCHIVE_BYTES as u64 {
            return Err("архив слишком большой".into());
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("загрузка {url}: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_ARCHIVE_BYTES {
            return Err("архив слишком большой".into());
        }
        buf.extend_from_slice(&chunk);
        on_progress(buf.len() as u64);
    }
    Ok(buf)
}

/// Expected hash for `name` from a `sha256sum` listing (`<hex>  <name>` or `<hex> *<name>`).
pub fn expected_sha256(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let hash = it.next()?;
        let file = it.next()?.trim_start_matches('*');
        (file == name && hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

async fn run(dir: PathBuf, asset: Asset, sums: Asset, version: &str) -> Result<(), String> {
    let archive = download(&asset.url, |bytes| STATE.lock().downloaded_bytes = bytes).await?;
    if asset.size > 0 && archive.len() as u64 != asset.size {
        return Err("Размер архива не совпадает с указанным в релизе".into());
    }
    set_state("verifying", "Проверка контрольной суммы");
    let sums_text = String::from_utf8_lossy(&download(&sums.url, |_| {}).await?).to_string();
    let expected =
        expected_sha256(&sums_text, &asset.name).ok_or("в SHA256SUMS нет строки для архива")?;
    let actual = hex::encode(Sha256::digest(&archive));
    if actual != expected {
        return Err(format!("контрольная сумма не совпала (ожидалась {expected}, получена {actual}), обновление отменено"));
    }
    set_state("installing", format!("Установка версии {version}"));
    let old_tab = std::fs::read_to_string(dir.join("Data/crontab")).ok();
    let dir2 = dir.clone();
    tokio::task::spawn_blocking(move || install(&dir2, &archive))
        .await
        .map_err(|e| format!("установка: {e}"))??;
    if let Some(old_tab) = old_tab {
        reinstall_crontab(&dir, &old_tab).await;
    }
    Ok(())
}

/// Only publish a complete release. The service binary is the last file to change.
fn install(dir: &Path, archive: &[u8]) -> Result<(), String> {
    let staging = dir.join(format!(".update-staging-{:016x}", rand::random::<u64>()));
    std::fs::create_dir(&staging).map_err(|e| format!("каталог распаковки: {e}"))?;
    let result = (|| {
        let gz = flate2::read::GzDecoder::new(archive);
        let mut tar = tar::Archive::new(gz);
        for entry in tar.entries().map_err(|e| format!("архив: {e}"))? {
            let mut entry = entry.map_err(|e| format!("архив: {e}"))?;
            let ty = entry.header().entry_type();
            if !(ty.is_file() || ty.is_dir()) {
                return Err(
                    "архив содержит недопустимый тип записи (ссылка или устройство)".into(),
                );
            }
            // unpack_in refuses absolute paths and `..` components
            let extracted = entry
                .unpack_in(&staging)
                .map_err(|e| format!("распаковка: {e}"))?;
            if !extracted {
                return Err("архив содержит недопустимый путь".into());
            }
        }
        let root = bundle_root(&staging).ok_or("в архиве нет файла crabindex")?;
        let bin = root.join("crabindex");
        let mut head = [0u8; 4];
        std::fs::File::open(&bin)
            .and_then(|mut f| f.read_exact(&mut head))
            .map_err(|e| format!("новый бинарник: {e}"))?;
        if head != *b"\x7fELF" {
            return Err("новый бинарник не является программой Linux".to_string());
        }
        for page in ["index.html", "admin/index.html", "docs/index.html"] {
            if !root.join("wwwroot").join(page).is_file() {
                return Err(format!("в архиве нет wwwroot/{page}"));
            }
        }
        publish_bundle(dir, &root)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn bundle_root(staging: &Path) -> Option<PathBuf> {
    if staging.join("crabindex").is_file() {
        return Some(staging.to_path_buf());
    }
    std::fs::read_dir(staging)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("crabindex").is_file())
}

/// Keep backups next to their targets. Data may be a separate filesystem.
fn publish_bundle(dir: &Path, root: &Path) -> Result<(), String> {
    let mut backups = Vec::new();
    let mut save_previous = |path: &Path| -> Result<(), String> {
        let saved = if path.try_exists().map_err(|e| e.to_string())? {
            let backup =
                path.with_file_name(format!(".update-prev-{:016x}", rand::random::<u64>()));
            std::fs::rename(path, &backup).map_err(|e| format!("{}: {e}", path.display()))?;
            Some(backup)
        } else {
            None
        };
        backups.push((path.to_path_buf(), saved));
        Ok(())
    };

    let result = (|| {
        for name in DATA_FILES {
            let src = root.join("Data").join(name);
            if !src.is_file() {
                continue;
            }
            let dst = dir.join("Data").join(name);
            if dst.is_dir() {
                return Err(format!("{} — каталог, ожидался файл", dst.display()));
            }
            save_previous(&dst)?;
            let mode = if name.ends_with(".sh") { 0o755 } else { 0o644 };
            replace_file(&src, &dst, mode)?;
        }

        let www = dir.join("wwwroot");
        save_previous(&www)?;
        std::fs::rename(root.join("wwwroot"), www).map_err(|e| format!("wwwroot: {e}"))?;
        replace_file(&root.join("crabindex"), &dir.join("crabindex"), 0o755)
    })();

    let mut failures = Vec::new();
    for (path, backup) in backups.into_iter().rev() {
        if result.is_ok() {
            if let Some(old) = backup {
                if let Err(e) = remove_entry(&old) {
                    log::warn(cat::HOST, format!("update: cleanup {}: {e}", old.display()));
                }
            }
        } else {
            if let Err(e) = remove_entry(&path) {
                failures.push(format!("{}: {e}", path.display()));
            }
            if let Some(old) = backup {
                if let Err(e) = std::fs::rename(&old, &path) {
                    failures.push(format!("{} → {}: {e}", old.display(), path.display()));
                }
            }
        }
    }

    result.map_err(|error| {
        if failures.is_empty() {
            error
        } else {
            format!("{error}. Не удалось восстановить {}", failures.join(", "))
        }
    })
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn replace_file(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    let tmp = dst.with_file_name(format!(".update-new-{:016x}", rand::random::<u64>()));
    let mut out = std::fs::File::create_new(&tmp).map_err(|e| format!("{}: {e}", dst.display()))?;
    let result = (|| -> std::io::Result<()> {
        std::io::copy(&mut std::fs::File::open(src)?, &mut out)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            out.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        out.sync_all()?;
        drop(out);
        std::fs::rename(&tmp, dst)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("{}: {e}", dst.display()))
}

const SYNC_MARKER: &str = "# crabindex-db: sync";

/// Match the installer's --db sync mode. Never turn sync clients into tracker parsers.
fn render_crontab(template: &str, dir: &Path, port: u16, sync: bool) -> String {
    let text = if sync {
        let mut filtered = format!("{SYNC_MARKER}\n");
        for line in template.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let first = line.split_whitespace().next().unwrap_or_default();
            if first.contains('=')
                || line.contains("/jsondb/")
                || line.contains("/cron/maintenance/")
            {
                filtered.push_str(line);
                filtered.push('\n');
            }
        }
        filtered
    } else {
        template.to_string()
    };
    text.replace("127.0.0.1:9117/", &format!("127.0.0.1:{port}/"))
        .replace("/opt/crabindex/", &format!("{}/", dir.display()))
}

fn scheduled_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
}

/// Only overwrite schedules matching the previous bundle. Keep operator changes intact.
fn updated_crontab(current: &str, old: &str, new: &str, dir: &Path, port: u16) -> Option<String> {
    let sync = current.lines().any(|line| line.trim() == SYNC_MARKER);
    let previous = render_crontab(old, dir, port, sync);
    if !scheduled_lines(current).eq(scheduled_lines(&previous)) {
        return None;
    }
    Some(render_crontab(new, dir, port, sync))
}

async fn reinstall_crontab(dir: &Path, old_tab: &str) {
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let Ok(tab) = std::fs::read_to_string(dir.join("Data/crontab")) else {
        return;
    };
    if tab == old_tab {
        return;
    }
    let apply = async {
        let current = Command::new("crontab")
            .arg("-l")
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| e.to_string())?;
        if !current.status.success() {
            return Err("cannot read the current schedule".to_string());
        }
        let current = std::str::from_utf8(&current.stdout).map_err(|e| e.to_string())?;
        let text = updated_crontab(current, old_tab, &tab, dir, crate::conf().listenport)
            .ok_or("custom schedule detected")?;
        let mut child = Command::new("crontab")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut stdin = child.stdin.take().ok_or("cannot open crontab stdin")?;
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        drop(stdin);
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("crontab exited with {status}"));
        }
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(10), apply).await {
        Ok(Ok(())) => log::info(cat::HOST, "update: crontab reinstalled"),
        Ok(Err(e)) => log::warn(cat::HOST, format!("update: crontab not reinstalled: {e}")),
        Err(_) => log::warn(cat::HOST, "update: crontab did not finish in 10 seconds"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v1.0.10"), Some((1, 0, 10)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("1.0.3-next+abc"), Some((1, 0, 3)));
        assert!(is_newer("v1.0.10", "1.0.9"));
        assert!(is_newer("1.1.0", "1.0.3-next"));
        assert!(!is_newer("1.0.3", "1.0.3-next"));
        assert!(!is_newer("1.0.2", "1.0.3"));
        assert!(!is_newer("garbage", "1.0.0"));
        assert_eq!(parse_version("2.invalid.0"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn sha256sums_lookup() {
        let s = format!(
            "{}  crabindex-linux-x86_64.tar.gz\n{} *crabindex-linux-arm64.tar.gz\n",
            "a".repeat(64),
            "B".repeat(64)
        );
        assert_eq!(
            expected_sha256(&s, "crabindex-linux-x86_64.tar.gz"),
            Some("a".repeat(64))
        );
        assert_eq!(
            expected_sha256(&s, "crabindex-linux-arm64.tar.gz"),
            Some("b".repeat(64))
        );
        assert_eq!(expected_sha256(&s, "crabindex-macos-arm64.tar.gz"), None);
    }

    #[test]
    fn parses_github_release() {
        let v = json!({
            "tag_name": "v1.0.4", "name": "v1.0.4", "published_at": "2026-09-26T10:00:00Z", "body": "notes",
            "html_url": "https://github.com/sheinices/crabindex/releases/tag/v1.0.4",
            "assets": [{ "name": "SHA256SUMS", "browser_download_url": "https://x/SHA256SUMS", "size": 10 }]
        });
        let r = parse_release(&v).unwrap();
        assert_eq!(r.version, "1.0.4");
        assert_eq!(r.assets[0].name, "SHA256SUMS");
        assert!(r.published_at.is_some());
    }

    #[test]
    fn only_a_complete_and_confirmed_release_can_start() {
        let name = "crabindex-linux-arm64.tar.gz";
        let mut release = parse_release(&json!({
            "tag_name": "v1.0.4",
            "assets": [{ "name": name, "browser_download_url": "https://github.com/x/archive", "size": 2048 }]
        }))
        .unwrap();
        assert!(release_assets(&release, name, None)
            .unwrap_err()
            .contains("SHA256SUMS"));
        release.assets.push(Asset {
            name: "SHA256SUMS".into(),
            url: "https://github.com/x/SHA256SUMS".into(),
            size: 1024,
        });
        assert!(release_assets(&release, name, Some("1.0.3")).is_err());
        assert!(release_assets(&release, name, Some("1.0.4")).is_ok());
        assert!(release_assets(&release, name, None).is_ok());

        let mut state = State::default();
        let archive = &release.assets[0];
        state.start("1.0.4", archive).unwrap();
        state.downloaded_bytes = 512;
        let progress = serde_json::to_value(&state).unwrap();
        assert_eq!(progress["totalBytes"], 2048);
        assert_eq!(progress["downloadedBytes"], 512);
        assert_eq!(state.stage, "downloading");
        assert!(state.started_at.is_some());
        assert!(state.start("1.0.5", archive).is_err());
        assert_eq!(state.downloaded_bytes, 512);
        assert_eq!(state.target.as_deref(), Some("1.0.4"));
        state.stage = "error".into();
        assert!(state.start("1.0.5", archive).is_ok());
        assert_eq!(state.downloaded_bytes, 0);
    }

    fn installation() -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("crab-update-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&tmp).unwrap();
        std::fs::create_dir(tmp.join("Data")).unwrap();
        std::fs::create_dir(tmp.join("wwwroot")).unwrap();
        std::fs::write(tmp.join("crabindex"), b"old").unwrap();
        std::fs::write(tmp.join("wwwroot/index.html"), b"old page").unwrap();
        std::fs::write(tmp.join("Data/crontab"), b"old jobs").unwrap();
        std::fs::write(tmp.join("init.yaml"), b"custom").unwrap();
        tmp
    }

    fn bundle(binary: &[u8], with_admin: bool) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gz);
        let mut add = |path: &str, data: &[u8]| {
            let path = format!("crabindex-1.0.4-linux-x86_64/{path}");
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            builder.append_data(&mut h, path, data).unwrap();
        };
        add("crabindex", binary);
        add("wwwroot/index.html", b"new page");
        add("wwwroot/docs/index.html", b"new docs");
        if with_admin {
            add("wwwroot/admin/index.html", b"new panel");
        }
        add("Data/crontab", b"new jobs");
        add("Data/example.yaml", b"new example");
        add("Data/run-job.sh", b"new runner");
        add("init.yaml", b"must be ignored");
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn assert_clean(dir: &Path) {
        for parent in [dir.to_path_buf(), dir.join("Data")] {
            for entry in std::fs::read_dir(parent).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().starts_with(".update-"), "{name:?}");
            }
        }
        assert_eq!(std::fs::read(dir.join("init.yaml")).unwrap(), b"custom");
    }

    #[test]
    fn install_swaps_files_from_a_bundle() {
        let tmp = installation();
        install(&tmp, &bundle(b"\x7fELFnew", true)).unwrap();
        assert_eq!(std::fs::read(tmp.join("crabindex")).unwrap(), b"\x7fELFnew");
        assert_eq!(
            std::fs::read(tmp.join("wwwroot/index.html")).unwrap(),
            b"new page"
        );
        assert_eq!(
            std::fs::read(tmp.join("wwwroot/admin/index.html")).unwrap(),
            b"new panel"
        );
        assert_eq!(
            std::fs::read(tmp.join("wwwroot/docs/index.html")).unwrap(),
            b"new docs"
        );
        assert_eq!(
            std::fs::read(tmp.join("Data/crontab")).unwrap(),
            b"new jobs"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["crabindex", "Data/run-job.sh"] {
                let mode = std::fs::metadata(tmp.join(name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o755);
            }
        }
        assert_clean(&tmp);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn install_rejects_non_elf_and_incomplete_ui_before_changes() {
        let tmp = installation();
        assert!(install(&tmp, &bundle(b"bad file", true)).is_err());
        assert!(install(&tmp, &bundle(b"\x7fELFnew", false))
            .unwrap_err()
            .contains("admin/index.html"));
        assert_eq!(std::fs::read(tmp.join("crabindex")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(tmp.join("wwwroot/index.html")).unwrap(),
            b"old page"
        );
        assert_eq!(
            std::fs::read(tmp.join("Data/crontab")).unwrap(),
            b"old jobs"
        );
        assert_clean(&tmp);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn a_failed_final_rename_restores_templates_and_webroot() {
        let tmp = installation();
        // Force the last rename to fail, even when running tests as root.
        std::fs::remove_file(tmp.join("crabindex")).unwrap();
        std::fs::create_dir(tmp.join("crabindex")).unwrap();
        assert!(install(&tmp, &bundle(b"\x7fELFnew", true)).is_err());
        assert_eq!(
            std::fs::read(tmp.join("wwwroot/index.html")).unwrap(),
            b"old page"
        );
        assert_eq!(
            std::fs::read(tmp.join("Data/crontab")).unwrap(),
            b"old jobs"
        );
        assert!(!tmp.join("Data/example.yaml").exists());
        assert!(!tmp.join("Data/run-job.sh").exists());
        assert_clean(&tmp);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn updates_preserve_sync_mode_paths_and_custom_schedules() {
        let template = include_str!("../../../Data/crontab");
        let dir = Path::new("/srv/crab");
        let active = render_crontab(template, dir, 9190, true);
        let next =
            format!("{template}\n0 4 * * * curl http://127.0.0.1:9117/cron/maintenance/new\n");
        let synced = updated_crontab(&active, template, &next, dir, 9190).unwrap();
        assert!(synced.starts_with(SYNC_MARKER));
        assert!(synced.contains("127.0.0.1:9190/cron/maintenance/new"));
        assert!(synced.contains("/srv/crab/Data/run-job.sh"));
        assert!(synced.contains("/jsondb/save"));
        assert!(!synced.contains("/cron/rutracker/"));
        let full = render_crontab(template, dir, 9190, false);
        assert!(updated_crontab(&full, template, &next, dir, 9190)
            .unwrap()
            .contains("/cron/rutracker/"));
        assert!(updated_crontab("0 5 * * * custom", template, &next, dir, 9190).is_none());
    }
}
