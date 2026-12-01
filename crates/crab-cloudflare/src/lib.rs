// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! crab-cloudflare - browser (FlareSolverr) + cffetch fallback for hosts behind Cloudflare.
//!
//! * [`clearance`] - per-host FlareSolverr sessions, crawl lane routing, timeout retries/recycle.
//! * [`cffetch`] - fast path through localhost cffetch with the browser's `cf_clearance` jar.
//! * [`controller`] - `/cron/cloudflare/warmup`.
#![allow(non_snake_case)]

use std::sync::Arc;

pub mod backoff;
pub mod cffetch;
pub mod clearance;
pub mod controller;
mod json_util;
pub mod stats;

pub use clearance::{
    extra_browser_headers, fetch_async, recycle_session, session_name_for,
    should_skip_fast_path_for_origin_503, FlareSolverrSolver,
};

/// Registers the FlareSolverr/cffetch solver with core networking.
pub fn init() {
    crab_core::net::cf::register_solver(Arc::new(FlareSolverrSolver));
}

/// HTTP routes owned by this crate (paths registered in lowercase).
pub fn router() -> axum::Router {
    controller::router()
}
