// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keep site-directed pauses across restarts. Only the request origin's
//! fingerprint is persisted alongside the public, aggregate failure details.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::parsing::parser_log;
use crate::trackers::{self, cycle};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
    Listing,
    Detail,
    Download,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    pub stage: Stage,
    pub http_status: u16,
    pub at_utc: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at_utc: Option<DateTime<Utc>>,
}

#[derive(Deserialize, Serialize)]
struct Checkpoint {
    source: String,
    refusal: Refusal,
}

fn path(tracker: &str) -> Option<&'static str> {
    match tracker {
        "anistar" => Some("Data/temp/anistar-release-refusal.json"),
        "viruseproject" => Some("Data/temp/viruseproject-release-refusal.json"),
        _ => None,
    }
}

fn source(host: &str) -> Option<String> {
    let origin = url::Url::parse(host).ok()?.origin().ascii_serialization();
    Some(cycle::compute_fingerprint(&[origin]))
}

pub fn last_refusal(tracker: &str, host: &str) -> Option<Refusal> {
    let saved = trackers::read_json_file::<Checkpoint>(path(tracker)?)?;
    (saved.source == source(host)?).then_some(saved.refusal)
}

pub(super) fn save(tracker: &str, host: &str, refusal: Option<Refusal>) {
    let (Some(path), Some(source)) = (path(tracker), source(host)) else {
        return;
    };
    let checkpoint = refusal.map(|refusal| Checkpoint { source, refusal });
    if let Err(error) = cycle::write_json_atomic(path, &checkpoint) {
        parser_log::write(tracker, format!("Could not save release status: {error}"));
    }
}
