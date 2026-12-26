// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Inspect files on disk. A lenient read or a cached copy can hide a damaged
//! file, and treating it as an empty bucket would remove a live index entry.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crab_core::fdb;
use crab_core::models::TorrentDetails;
use crab_core::trackers::{self, Cancelled};
use flate2::bufread::GzDecoder;
use indexmap::IndexMap;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::{log_progress, IssueBucket, PROGRESS_CURRENT, PROGRESS_TOTAL};

const MAX_JSON_BYTES: u64 = 32 * 1024 * 1024;

pub(super) enum Problem {
    Missing,
    OtherLayout(String),
    Unreadable,
    Oversized,
    TrailingData,
}

impl Problem {
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::Missing | Self::Unreadable => "unreadable",
            Self::OtherLayout(_) => "otherLayout",
            Self::Oversized => "oversized",
            Self::TrailingData => "trailingData",
        }
    }

    fn from_io(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::Missing
        } else {
            Self::Unreadable
        }
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T, Problem> {
    fdb::pace::before_read();
    if !path.symlink_metadata().map_err(Problem::from_io)?.is_file() {
        return Err(Problem::Unreadable);
    }
    let mut compressed = BufReader::new(File::open(path).map_err(Problem::from_io)?);
    let decoder = GzDecoder::new(&mut compressed);
    let mut input = BufReader::new(decoder).take(MAX_JSON_BYTES + 1);
    let rows = serde_json::from_reader(&mut input);
    if input.limit() == 0 {
        return Err(Problem::Oversized);
    }
    let rows = rows.map_err(|_| Problem::Unreadable)?;
    if !compressed.fill_buf().map_err(Problem::from_io)?.is_empty() {
        return Err(Problem::TrailingData);
    }
    Ok(rows)
}

/// A change of fdbPathLevels must not make full mode retire every key
/// from the previous directory layout.
pub(super) fn read_indexed(
    key: &str,
    path: &str,
    levels: i32,
) -> Result<IndexMap<String, Option<TorrentDetails>>, Problem> {
    match read(Path::new(path)) {
        Err(Problem::Missing) => {
            let alternate = fdb::shard_path(key, if levels == 2 { 1 } else { 2 });
            fs::symlink_metadata(&alternate).map_err(Problem::from_io)?;
            Err(Problem::OtherLayout(alternate))
        }
        result => result,
    }
}

fn shard_name(dir: &str, file: &str) -> bool {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    hex(dir)
        && hex(file)
        && match dir.len() {
            1 => file.len() == 32 && file.starts_with(dir),
            2 => file.len() == 30,
            _ => false,
        }
}

fn entries(path: &Path, errors: &mut usize) -> Vec<fs::DirEntry> {
    let Ok(items) = fs::read_dir(path) else {
        *errors += 1;
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in items {
        match entry {
            Ok(entry) => files.push(entry),
            Err(_) => *errors += 1,
        }
    }
    files.sort_by_cached_key(|e| e.file_name());
    files
}

pub(super) fn inspect_unindexed(
    expected: &HashSet<String>,
    sample_size: i32,
    ct: &CancellationToken,
    console: bool,
) -> Result<Value, Cancelled> {
    let mut issues = IssueBucket::new(sample_size);
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut errors = 0;
    let root = Path::new("Data/fdb");
    let mut folders = Vec::new();
    match root.symlink_metadata() {
        Ok(meta) if meta.is_dir() => folders.push(root.to_path_buf()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => errors += 1,
    }
    let mut last_log = Instant::now();
    log_progress(console, "maintenance: checking files outside masterDb…");
    // Both supported layouts have one subdirectory. Walk a directory at a
    // time instead of retaining millions of paths. Never follow symlinks.
    PROGRESS_CURRENT.store(0, Ordering::SeqCst);
    PROGRESS_TOTAL.store(folders.len() as i64, Ordering::SeqCst);
    while let Some(dir) = folders.pop() {
        trackers::check(ct)?;
        for entry in entries(&dir, &mut errors) {
            trackers::check(ct)?;
            let Ok(file_type) = entry.file_type() else {
                errors += 1;
                continue;
            };
            if dir == root && file_type.is_dir() {
                folders.push(entry.path());
                PROGRESS_TOTAL.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".tmp") {
                continue;
            }
            let path = entry.path();
            let relative = path.to_string_lossy().replace('\\', "/");
            if expected.contains(&relative) {
                continue;
            }
            let folder = dir.file_name().unwrap_or_default().to_string_lossy();
            let kind = if shard_name(&folder, &name) {
                match read::<BTreeMap<String, IgnoredAny>>(&path) {
                    Ok(rows) if rows.is_empty() => "empty",
                    Ok(_) => "nonEmpty",
                    Err(problem) => problem.kind(),
                }
            } else {
                "unknownPath"
            };
            *counts.entry(kind).or_default() += 1;
            issues.add_sample(|| json!({ "path": relative, "kind": kind }));
            if console && last_log.elapsed() >= Duration::from_secs(5) {
                log_progress(
                    true,
                    &format!(
                        "maintenance: checked {} files outside masterDb",
                        issues.count
                    ),
                );
                last_log = Instant::now();
            }
        }
        PROGRESS_CURRENT.fetch_add(1, Ordering::SeqCst);
    }
    let mut report = issues.to_value();
    report["byContent"] = json!(counts);
    report["directoryErrors"] = json!(errors);
    Ok(report)
}
