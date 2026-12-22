// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Per-host browser backoff. When most browser requests to a site keep failing (challenge not
//! solved, tabs crashing, timeouts), hammering FlareSolverr only burns CPU: the host goes into
//! backoff and browser requests are skipped for a while (the cffetch fast path still runs). The
//! pause doubles on every failed probe, up to `backoffMaxMinutes`, and one successful request
//! ends it. A run of browser timeouts can also trigger a pause when individual requests
//! take so long that the ratio window never receives enough samples.

use chrono::{DateTime, Duration, Utc};
use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::VecDeque;

/// Window the failure ratio is computed over.
const WINDOW_MINUTES: i64 = 30;
/// Minimum sample size for the failure ratio.
const MIN_REQUESTS: usize = 8;
/// At five minutes per timeout only six attempts fit in the ratio window.
const TIMEOUT_STREAK: u8 = 3;
/// Backoff starts when at most this share of the window succeeded.
const MAX_OK_RATIO: f64 = 0.25;
const KEEP: usize = 200;

#[derive(Default)]
struct HostState {
    outcomes: VecDeque<(DateTime<Utc>, bool)>,
    consecutive_timeouts: u8,
    /// Skip browser requests until then; `None` when not backing off.
    until: Option<DateTime<Utc>>,
    /// Doublings applied so far (0 = first pause).
    level: u32,
    since: Option<DateTime<Utc>>,
    /// True while the one probe allowed after `until` is in flight.
    probing: bool,
    entered: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Success,
    Failure,
    Timeout,
}

impl HostState {
    fn resume(&mut self) {
        self.until = None;
        self.since = None;
        self.level = 0;
        self.probing = false;
        self.consecutive_timeouts = 0;
        self.outcomes.clear();
    }

    fn observe(&mut self, now: DateTime<Utc>, outcome: Outcome) {
        // A shared solver can spend time on other hosts between two attempts.
        // Only a gap longer than the window breaks an otherwise continuous streak.
        let cutoff = now - Duration::minutes(WINDOW_MINUTES);
        if self.outcomes.back().is_none_or(|(t, _)| *t < cutoff) {
            self.consecutive_timeouts = 0;
        }
        if outcome == Outcome::Timeout {
            self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
        } else {
            self.consecutive_timeouts = 0;
        }
        self.outcomes.push_back((now, outcome == Outcome::Success));
        while self.outcomes.len() > KEEP {
            self.outcomes.pop_front();
        }
    }
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackoffInfo {
    pub host: String,
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub level: u32,
    /// Outcomes in the window that triggered the initial pause.
    pub ok_ratio: f64,
    pub window_requests: usize,
    /// Zero if the failure ratio alone triggered the pause.
    pub timeout_streak: u8,
    pub entered: u64,
}

static HOSTS: Lazy<DashMap<String, HostState>> = Lazy::new(DashMap::new);

fn settings() -> (bool, i64, i64) {
    let c = crab_core::conf();
    let f = &c.flaresolverr;
    (
        f.backoff,
        f.backoffMinutes.max(1) as i64,
        f.backoffMaxMinutes.max(f.backoffMinutes.max(1)) as i64,
    )
}

fn prune_window(st: &mut HostState, now: DateTime<Utc>) {
    let cutoff = now - Duration::minutes(WINDOW_MINUTES);
    while st
        .outcomes
        .front()
        .map(|(t, _)| *t < cutoff)
        .unwrap_or(false)
    {
        st.outcomes.pop_front();
    }
}

fn window(st: &HostState) -> (usize, usize) {
    let ok = st.outcomes.iter().filter(|(_, ok)| *ok).count();
    (st.outcomes.len(), ok)
}

/// Owns the single trial request after a pause. If it exits before a browser
/// outcome is recorded (for example, session allocation fails), defer the next trial.
#[derive(Debug)]
pub(crate) struct Probe {
    host: String,
    until: DateTime<Utc>,
    cancelled: bool,
}

impl Probe {
    /// The caller stopped during setup, before a page request was sent.
    pub(crate) fn cancel(mut self) {
        self.cancelled = true;
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.cancelled {
            if let Some(mut st) = HOSTS.get_mut(&self.host) {
                if st.until == Some(self.until) {
                    st.probing = false;
                }
            }
            return;
        }
        record(&self.host, Outcome::Failure, Some(self.until), Utc::now());
    }
}

/// Inspect an existing pause without claiming its first retry.
pub(crate) fn retry_at(host: &str) -> Option<DateTime<Utc>> {
    if !settings().0 {
        return None;
    }
    let st = HOSTS.get(&host.trim().to_ascii_lowercase())?;
    let until = st.until?;
    let now = Utc::now();
    if until > now {
        Some(until)
    } else {
        st.probing.then(|| now + Duration::seconds(5))
    }
}

/// A keep-alive must not spend the first retry on an unrelated search page.
/// After a single timeout, give the next real request priority for one window.
pub(crate) fn allow_warmup(host: &str) -> bool {
    if !settings().0 {
        return true;
    }
    let Some(st) = HOSTS.get(&host.trim().to_ascii_lowercase()) else {
        return true;
    };
    let cutoff = Utc::now() - Duration::minutes(WINDOW_MINUTES);
    st.until.is_none()
        && (st.consecutive_timeouts == 0 || st.outcomes.back().is_none_or(|(at, _)| *at < cutoff))
}

/// A regular request may recover without needing a browser. Do not clear an
/// active pause, or interfere with the result of a running browser probe.
pub(crate) fn site_available(host: &str) {
    let Some(mut st) = HOSTS.get_mut(&host.trim().to_ascii_lowercase()) else {
        return;
    };
    if !st.probing && st.until.is_some_and(|until| until <= Utc::now()) {
        st.resume();
    }
}

/// An active pause rejects the request. After expiry, exactly one caller owns the probe.
pub(crate) fn admit(host: &str) -> Result<Option<Probe>, DateTime<Utc>> {
    let (enabled, _, _) = settings();
    if !enabled {
        return Ok(None);
    }
    let key = host.trim().to_lowercase();
    let mut st = HOSTS.entry(key.clone()).or_default();
    let Some(until) = st.until else {
        return Ok(None);
    };
    if Utc::now() < until || st.probing {
        return Err(until);
    }
    st.probing = true;
    Ok(Some(Probe {
        host: key,
        until,
        cancelled: false,
    }))
}

/// Record a browser outcome (also the probe's); returns `true` when the host just entered or
/// extended a backoff, so the caller can log it once.
pub fn note(host: &str, ok: bool) -> bool {
    let outcome = if ok {
        Outcome::Success
    } else {
        Outcome::Failure
    };
    record(host, outcome, None, Utc::now())
}

pub(crate) fn note_timeout(host: &str) -> bool {
    record(host, Outcome::Timeout, None, Utc::now())
}

fn record(
    host: &str,
    outcome: Outcome,
    unfinished_probe: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    let (enabled, base_min, max_min) = settings();
    let key = host.trim().to_lowercase();
    if key.is_empty() {
        return false;
    }
    let mut st = HOSTS.entry(key).or_default();
    if let Some(until) = unfinished_probe {
        if !st.probing || st.until != Some(until) {
            return false;
        }
    }
    if !enabled || (outcome == Outcome::Success && st.until.is_some()) {
        // A successful probe starts a fresh window. Old failures must not
        // immediately pause a recovered host on its next transient error.
        st.resume();
        return false;
    }
    // Keep the original window and reason visible throughout a long pause.
    // Failed probes change the next deadline, not the initial diagnosis.
    let was_probe = st.probing;
    st.probing = false;
    if st.until.is_some() && was_probe {
        // probe failed: double the pause
        st.level = (st.level + 1).min(16);
        let mins = (base_min << st.level).min(max_min);
        st.until = Some(now + Duration::minutes(mins));
        st.entered += 1;
        return true;
    }
    if st.until.is_some() {
        return false;
    }
    st.observe(now, outcome);
    if outcome == Outcome::Success {
        return false;
    }
    prune_window(&mut st, now);
    let (n, oks) = window(&st);
    if st.consecutive_timeouts >= TIMEOUT_STREAK
        || (n >= MIN_REQUESTS && (oks as f64) / (n as f64) <= MAX_OK_RATIO)
    {
        st.level = 0;
        st.until = Some(now + Duration::minutes(base_min.min(max_min)));
        st.since = Some(now);
        st.entered += 1;
        return true;
    }
    false
}

/// Hosts currently backing off (admin panel, health).
pub fn active() -> Vec<BackoffInfo> {
    if !settings().0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for e in HOSTS.iter() {
        let st = e.value();
        let Some(until) = st.until else { continue };
        let (n, oks) = window(st);
        out.push(BackoffInfo {
            host: e.key().clone(),
            since: st.since.unwrap_or(until),
            until,
            level: st.level,
            ok_ratio: if n > 0 {
                (oks as f64 / n as f64 * 100.0).round() / 100.0
            } else {
                0.0
            },
            window_requests: n,
            timeout_streak: if st.consecutive_timeouts >= TIMEOUT_STREAK {
                st.consecutive_timeouts
            } else {
                0
            },
            entered: st.entered,
        });
    }
    out.sort_by(|a, b| a.host.cmp(&b.host));
    out
}

/// End the pause for `host` now (panel button).
pub fn clear(host: &str) -> bool {
    let key = host.trim().to_lowercase();
    match HOSTS.get_mut(&key) {
        Some(mut st) if st.until.is_some() => {
            st.resume();
            true
        }
        _ => false,
    }
}

pub fn reset() {
    HOSTS.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crab_core::config::{set_current, AppOptions};

    // the state is global: tests of this module run one at a time
    static SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    fn configure(enabled: bool) {
        let mut c = AppOptions::default();
        c.flaresolverr.backoff = enabled;
        c.flaresolverr.backoffMinutes = 15;
        c.flaresolverr.backoffMaxMinutes = 120;
        set_current(c);
        reset();
    }

    #[test]
    fn only_a_real_request_can_end_a_pause_after_the_deadline() {
        let _g = SERIAL.lock();
        configure(true);
        let host = "forum.test";
        assert!(allow_warmup(host));
        for _ in 0..3 {
            note_timeout(host);
            assert!(!allow_warmup(host));
        }
        site_available(host);
        assert!(retry_at(host).is_some());

        HOSTS.get_mut(host).unwrap().until = Some(Utc::now() - Duration::seconds(1));
        assert!(retry_at(host).is_none());
        assert!(!allow_warmup(host));
        let probe = admit(host).unwrap().unwrap();
        site_available(host);
        assert!(!allow_warmup(host));
        probe.cancel();
        site_available(host);
        assert!(allow_warmup(host));
        assert!(active().is_empty());
    }

    #[test]
    fn enters_after_a_bad_window_and_doubles_on_failed_probes() {
        let _g = SERIAL.lock();
        configure(true);
        let h = "bad.test";
        for _ in 0..7 {
            assert!(!note(h, false));
        }
        assert!(
            admit(h).unwrap().is_none(),
            "no decision below MIN_REQUESTS"
        );
        assert!(note(h, false), "8th failure with 0% ok enters backoff");
        let until = admit(h).unwrap_err();
        assert_eq!(retry_at(h), Some(until));
        assert!(until > Utc::now() + Duration::minutes(14));
        let a = active();
        assert_eq!((a.len(), a[0].level, a[0].window_requests), (1, 0, 8));
        assert_eq!(a[0].timeout_streak, 0);

        // time passes: emulate by moving `until` into the past
        HOSTS.get_mut(h).unwrap().until = Some(Utc::now() - Duration::seconds(1));
        assert!(
            retry_at(h).is_none(),
            "reading the deadline leaves the retry available"
        );
        let probe = admit(h).unwrap().unwrap();
        assert!(retry_at(h).is_some_and(|t| t > Utc::now()));
        assert!(
            admit(h).is_err(),
            "second caller still waits while the probe is out"
        );
        drop(probe); // session setup failed before recording an outcome
        let a = active();
        assert_eq!(a[0].level, 1);
        assert!(a[0].until > Utc::now() + Duration::minutes(29));

        HOSTS.get_mut(h).unwrap().until = Some(Utc::now() - Duration::seconds(1));
        let probe = admit(h).unwrap().unwrap();
        assert!(!note(h, true), "a good probe ends the pause");
        drop(probe);
        assert!(admit(h).unwrap().is_none());
        assert!(retry_at(h).is_none());
        assert!(active().is_empty());
    }

    #[test]
    fn ratio_at_one_quarter_still_starts_a_pause_without_a_timeout_streak() {
        let _g = SERIAL.lock();
        configure(true);
        let host = "mixed.test";
        for ok in [true, false, false, true, false, false, false] {
            assert!(!note(host, ok));
        }
        assert!(note_timeout(host));
        let pause = &active()[0];
        assert_eq!(pause.window_requests, 8);
        assert_eq!(pause.ok_ratio, 0.25);
        assert_eq!(pause.timeout_streak, 0);
    }

    #[test]
    fn mostly_good_hosts_never_back_off_and_disable_switch_works() {
        let _g = SERIAL.lock();
        configure(true);
        for i in 0..20 {
            note("ok.test", i % 3 != 0);
        }
        assert!(admit("ok.test").unwrap().is_none());
        configure(false);
        for _ in 0..20 {
            note("off.test", false);
            assert!(!note_timeout("off.test"));
        }
        assert!(admit("off.test").unwrap().is_none());
        assert!(!clear("off.test"));
    }

    #[test]
    fn slow_timeouts_pause_per_host_even_when_the_ratio_window_is_too_small() {
        let _g = SERIAL.lock();
        configure(true);
        let now = Utc::now();
        let timeout = |host, seconds| {
            record(
                host,
                Outcome::Timeout,
                None,
                now - Duration::seconds(seconds),
            )
        };
        // Two sites sharing the same browser, with five-minute timeouts.
        // The second site waited another 25 minutes for its third turn.
        assert!(!timeout("second.test", 1802));
        assert!(!timeout("second.test", 1501));
        assert!(!timeout("slow.test", 903));
        assert!(!timeout("slow.test", 602));
        assert!(timeout("SLOW.TEST", 301));
        assert!(timeout("second.test", 0));
        let third_timeout = now - Duration::seconds(301);
        assert_eq!(
            retry_at("slow.test"),
            Some(third_timeout + Duration::minutes(15))
        );
        assert_eq!(retry_at("second.test"), Some(now + Duration::minutes(15)));
        assert!(retry_at("idle.test").is_none());

        assert!(clear("slow.test"));
        assert!(!note_timeout("slow.test"));
        assert!(retry_at("slow.test").is_none());
    }

    #[test]
    fn timeout_streak_is_interrupted_by_success_other_errors_and_long_idle_gaps() {
        let _g = SERIAL.lock();
        configure(true);
        for (host, ok) in [("recovered.test", true), ("different.test", false)] {
            assert!(!note_timeout(host));
            assert!(!note_timeout(host));
            assert!(!note(host, ok));
            assert!(!note_timeout(host));
            assert!(!note_timeout(host));
            assert!(note_timeout(host));
        }
        let old = Utc::now() - Duration::minutes(31);
        assert!(!record("idle.test", Outcome::Timeout, None, old));
        assert!(!record("idle.test", Outcome::Timeout, None, old));
        assert!(!note_timeout("idle.test"));
    }

    #[test]
    fn only_one_attempt_is_admitted_per_probe_and_recovery_clears_the_streak() {
        let _g = SERIAL.lock();
        configure(true);
        let host = "probe.test";
        for _ in 0..3 {
            note_timeout(host);
        }
        HOSTS.get_mut(host).unwrap().until = Some(Utc::now() - Duration::seconds(1));
        admit(host).unwrap().unwrap().cancel();
        assert!(retry_at(host).is_none());
        assert_eq!(active()[0].level, 0, "cancelled before sending a request");

        for minutes in [30, 60, 120, 120] {
            HOSTS.get_mut(host).unwrap().until = Some(Utc::now() - Duration::seconds(1));
            let probe = admit(host).unwrap().unwrap();
            assert!(admit(host).is_err());
            let before = Utc::now();
            assert!(note_timeout(host));
            let until = retry_at(host).unwrap();
            assert!(until >= before + Duration::minutes(minutes));
            assert!(until <= Utc::now() + Duration::minutes(minutes));
            drop(probe);
            assert_eq!(retry_at(host), Some(until));
            let pause = &active()[0];
            assert_eq!(pause.timeout_streak, 3);
            assert_eq!(pause.window_requests, 3);
        }
        HOSTS.get_mut(host).unwrap().until = Some(Utc::now() - Duration::seconds(1));
        let probe = admit(host).unwrap().unwrap();
        assert!(!note(host, true));
        drop(probe);
        assert!(!note_timeout(host));
        assert!(active().is_empty());
    }
}
