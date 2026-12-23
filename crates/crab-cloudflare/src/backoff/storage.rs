// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Only the pause summary survives restart. In-flight probes, individual
//! requests and browser sessions belong to the process that issued them.

use super::{active, settings, BackoffInfo, HostState, HOSTS, KEEP, MAX_LEVEL};
use chrono::{Duration, Utc};
use crab_core::log::{self, cat};
use parking_lot::Mutex;
use std::io;

static FILE: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn open(path: &str) -> bool {
    let mut file = FILE.lock();
    if file.is_some() {
        return false;
    }
    *file = Some(path.to_owned());
    match restore(path) {
        Ok(0) => {}
        Ok(count) => log::info(
            cat::HOST,
            format!("FlareSolverr: восстановлено пауз для {count} сайтов"),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => log::warn(
            cat::HOST,
            format!("FlareSolverr: не удалось прочитать {path}: {error}"),
        ),
    }
    true
}

fn valid_host(host: &str) -> bool {
    url::Host::parse(host).is_ok_and(|parsed| parsed.to_string() == host)
}

fn restore(path: &str) -> io::Result<usize> {
    let data = std::fs::read(path)?;
    let pauses: Vec<BackoffInfo> = serde_json::from_slice(&data).map_err(|error| {
        let location = format!(
            "invalid JSON at line {}, column {}",
            error.line(),
            error.column()
        );
        io::Error::new(io::ErrorKind::InvalidData, location)
    })?;
    let (enabled, _, max_minutes) = settings();
    let now = Utc::now();
    let latest = now + Duration::minutes(max_minutes);
    let mut restored = 0;
    let mut changed = false;
    for mut pause in pauses {
        if !enabled
            || pause.until <= now
            || pause.since > now
            || pause.level > MAX_LEVEL
            || !(1..=KEEP).contains(&pause.window_requests)
            || !(0.0..=1.0).contains(&pause.ok_ratio)
            || !valid_host(&pause.host)
        {
            changed = true;
            continue;
        }
        if pause.until > latest {
            pause.until = latest;
            changed = true;
        }
        HOSTS.insert(
            pause.host.clone(),
            HostState {
                entered: pause.entered,
                pause: Some(pause),
                ..HostState::default()
            },
        );
        restored += 1;
    }
    // A later restart must not bring back disabled pauses or extend a deadline
    // that was shortened by a lower backoffMaxMinutes.
    if changed {
        write_snapshot(path);
    }
    Ok(restored)
}

/// Take the snapshot under the writer lock so a concurrent clear cannot be
/// overwritten by an older snapshot. Never call with a HOSTS guard held.
pub(super) fn save() {
    let file = FILE.lock();
    if let Some(path) = file.as_deref() {
        write_snapshot(path);
    }
}

fn write_snapshot(path: &str) {
    let now = Utc::now();
    let mut pauses = active();
    pauses.retain(|p| p.until > now && valid_host(&p.host));
    let result = serde_json::to_string(&pauses)
        .map_err(io::Error::other)
        .and_then(|json| crab_core::config::write_atomically_private(path, &json));
    if let Err(error) = result {
        log::warn(
            cat::HOST,
            format!("FlareSolverr: не удалось сохранить {path}: {error}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backoff::tests::{configure, expire, SERIAL};
    use crate::backoff::{
        admit, allow_warmup, clear, note, note_timeout, reset, retry_at, site_available,
    };

    struct Store(String);

    impl Store {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("crab-pauses-{}.json", rand::random::<u64>()));
            let store = Self(path.to_str().unwrap().to_owned());
            open(&store.0);
            store
        }

        fn restart(&self, enabled: bool) {
            *FILE.lock() = None;
            configure(enabled);
            open(&self.0);
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            *FILE.lock() = None;
            reset();
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn restart_preserves_deadlines_and_failed_probe_escalation() {
        let _guard = SERIAL.lock();
        configure(true);
        let store = Store::new();
        let host = "forum.test";
        assert!(!note_timeout(host));
        assert!(!note_timeout(host));
        assert!(!std::path::Path::new(&store.0).exists());
        assert!(note_timeout("FORUM.TEST"));
        for i in 0..8 {
            note("other.test", i < 2);
        }
        let before = active();
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].timeout_streak, 3);
        assert_eq!(before[1].ok_ratio, 0.25);
        store.restart(true);
        assert_eq!(active(), before);
        assert_eq!(admit(host).unwrap_err(), before[0].until);
        assert!(!allow_warmup(host));
        assert!(clear("OTHER.test"));

        expire(host);
        let probe = admit(host).unwrap().unwrap();
        assert!(admit(host).is_err());
        assert!(note_timeout(host));
        drop(probe);
        let extended = active();
        assert_eq!(extended.len(), 1);
        assert_eq!(extended[0].since, before[0].since);
        assert_eq!(extended[0].level, 1);
        assert_eq!(extended[0].entered, 2);
        assert!(extended[0].until > Utc::now() + Duration::minutes(29));
        store.restart(true);
        assert_eq!(active(), extended);

        expire(host);
        let probe = admit(host).unwrap().unwrap();
        assert!(!note(host, true));
        drop(probe);
        store.restart(true);
        assert!(active().is_empty());
        assert!(allow_warmup(host));
    }

    #[test]
    fn restart_caps_an_excessive_deadline_only_once() {
        let _guard = SERIAL.lock();
        configure(true);
        let store = Store::new();
        let host = "long-pause.test";
        for _ in 0..3 {
            note_timeout(host);
        }
        let mut pauses = active();
        pauses[0].until = Utc::now() + Duration::days(1);
        std::fs::write(&store.0, serde_json::to_vec(&pauses).unwrap()).unwrap();

        let earliest = Utc::now() + Duration::minutes(120);
        store.restart(true);
        let shortened = retry_at(host).unwrap();
        assert!(shortened >= earliest);
        assert!(shortened <= Utc::now() + Duration::minutes(120));
        store.restart(true);
        assert_eq!(retry_at(host), Some(shortened));
    }

    #[test]
    fn restart_ignores_expired_invalid_and_disabled_pauses() {
        let _guard = SERIAL.lock();
        configure(true);
        let store = Store::new();
        for _ in 0..3 {
            note_timeout("active.test");
            note_timeout("expired.test");
            note_timeout("https://example.test/path?secret=private");
        }
        let data = std::fs::read_to_string(&store.0).unwrap();
        assert!(!data.contains("private"));
        let mut pauses: Vec<BackoffInfo> = serde_json::from_str(&data).unwrap();
        assert_eq!(pauses.len(), 2);
        pauses[1].since = Utc::now() - Duration::minutes(16);
        pauses[1].until = Utc::now() - Duration::minutes(1);
        std::fs::write(&store.0, serde_json::to_vec(&pauses).unwrap()).unwrap();
        store.restart(true);
        assert_eq!(active(), pauses[..1]);
        assert!(admit("expired.test").unwrap().is_none());
        store.restart(false);
        assert!(HOSTS.is_empty());
        store.restart(true);
        assert!(active().is_empty(), "disabled pauses must not reappear");

        std::fs::write(&store.0, b"[truncated").unwrap();
        store.restart(true);
        assert!(active().is_empty());
        for _ in 0..3 {
            note_timeout("recovered.test");
        }
        store.restart(true);
        assert!(retry_at("recovered.test").is_some());
        expire("recovered.test");
        site_available("recovered.test");
        store.restart(true);
        assert!(active().is_empty());
    }

    #[test]
    fn a_write_failure_keeps_the_pause_in_memory_and_the_next_change_retries() {
        let _guard = SERIAL.lock();
        configure(true);
        let store = Store::new();
        std::fs::create_dir(&store.0).unwrap();
        for _ in 0..3 {
            note_timeout("one.test");
        }
        assert!(retry_at("one.test").is_some());

        std::fs::remove_dir(&store.0).unwrap();
        for _ in 0..3 {
            note_timeout("two.test");
        }
        let expected = active();
        assert_eq!(expected.len(), 2);
        store.restart(true);
        assert_eq!(active(), expected);
    }

    #[test]
    fn concurrent_pause_and_clear_operations_persist_the_latest_state() {
        let _guard = SERIAL.lock();
        configure(true);
        let store = Store::new();
        std::thread::scope(|scope| {
            for i in 0..8 {
                scope.spawn(move || {
                    let host = format!("forum-{i}.test");
                    for _ in 0..3 {
                        note_timeout(&host);
                    }
                    if i % 2 == 0 {
                        assert!(clear(&host));
                    }
                });
            }
        });
        let expected = active();
        assert_eq!(expected.len(), 4);
        store.restart(true);
        assert_eq!(active(), expected);
        reset();
        store.restart(true);
        assert!(active().is_empty());
    }
}
