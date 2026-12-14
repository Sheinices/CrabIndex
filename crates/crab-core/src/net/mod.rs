// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Networking: HTTP client with proxy rotation and Cloudflare fallback.
pub mod cf;
pub mod http;
mod torrentby_tls;

pub use http::{
    cp1251, download, get, get_json, post, post_json, raw_client, BaseResponse, PostBody, Req,
    USER_AGENT,
};

/// Real client IP resolved by the host HTTP pipeline after applying trusted proxy settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedClientIp(pub Option<std::net::IpAddr>);
