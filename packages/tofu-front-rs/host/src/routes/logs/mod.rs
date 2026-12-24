//! Native Rust handlers for log aggregates, differential log digest,
//! log noise cleaning, storage-independent diagnostics,
//! file-change extraction, and language detection
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes/logs/{log_aggregates,log_signals,log_diagnostics}.py`
//! + `lib/log_clean/` + `packages/tofu-core-rs/src/tools_catalog` + `lib/text_lang/`):
//! - `GET` / `HEAD` `/api/v4/logs/aggregates` (`log_aggregate.query`, fail-open)
//! - `GET` / `HEAD` `/api/v4/logs/digest` (`log_aggregate.query` + `data/config/log_digest_baseline.json`;
//!   storage outages use the native incident-journal reader)
//! - `POST` `/api/v4/logs/client` (private browser relay with durable append)
//! - `POST` `/api/v4/logs/clean` (pure 7-pass log-noise cleaning pipeline)
//! - `GET` / `HEAD` `/api/v4/logs/diagnostics` (admin, storage-independent
//!   `incident.jsonl` + bounded managed-stream fallback (native-storage-host.log,
//!   server-manager.log, server-console.log, legacy error.log) + inventory + maintenance)
//! - `POST` `/api/v4/messages/cost` (pure single cost engine via `pricing::compute_cost`)
//! - `POST` `/api/v4/messages/cost/batch` (batch cost calculation up to 5,000 items)
//! - `POST` `/api/v4/logs/compress` (validates empty text natively; non-empty falls through to LLM)
//! - `POST` `/api/v4/messages/extract-file-changes` (pure stateless projection)
//! - `POST` `/api/v4/messages/extract-file-changes/batch` (pure batch projection)
//! - `POST` `/api/v4/text/detect-language` (Tier-0 script fast-path + heuristic;
//!   falls through cleanly when ambiguous text requests fastText Tier-1)

#[path = "../client_log_relay.rs"]
mod client_relay;
#[path = "../log_fingerprint.rs"]
mod log_fingerprint;
use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, now_millis, optional_str, parse_json_body, pricing, query_param,
    require_owner_id, unix_secs_from_civil, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_json_response, v4_unauthorized, CivilDateTime,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use log_fingerprint::{fingerprint_text, incident_fingerprint, replay_log_lines_slice};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

mod aggregates;
mod diagnose;
mod extractors;
mod helpers;

use aggregates::{
    handle_aggregates, handle_clean, handle_client_relay, handle_compress, handle_digest,
};
use diagnose::{diagnose_logs_native, handle_diagnostics};
use extractors::{
    handle_detect_language, handle_extract_file_changes, handle_extract_file_changes_batch,
    handle_message_cost, handle_message_cost_batch,
};
use helpers::{
    coerce_args, grep_hint, project_aggregate_row, py_round_half_to_even, round2, round4,
    sample_rid, snapshot_interval_sec, split_root, utc_iso_from_f64, utc_iso_from_ms, val_i64,
    val_str,
};

const VALID_LEVELS: [&str; 5] = ["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];

const VALID_SORTS: [&str; 3] = ["count", "last_seen", "level"];

const BASELINE_CAP: usize = 5_000;

const SAMPLE_EXCERPT: usize = 240;

const MIN_SPAN_HOURS: f64 = 1.0 / 60.0;

const ESCALATE_FLOOR_PER_HOUR: f64 = 6.0;

const RESOLVE_HOURS: f64 = 24.0;

const CHINESE_RATIO_THRESHOLD: f64 = 0.30;

const ENGLISH_RATIO_THRESHOLD: f64 = 0.55;

const MIN_CHARS_FOR_DETECTION: usize = 8;

const SCRIPT_FASTPATH_RATIO: f64 = 0.50;

enum LogsRoute {
    Aggregates,
    Digest,
    Clean,
    Compress,
    ClientRelay,
    Diagnostics,
    MessageCost,
    MessageCostBatch,
    ExtractFileChanges,
    ExtractFileChangesBatch,
    DetectLanguage,
}

fn match_route(method: &Method, path: &str) -> Option<LogsRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/logs/aggregates") => Some(LogsRoute::Aggregates),
        (&Method::GET | &Method::HEAD, "/api/v4/logs/digest") => Some(LogsRoute::Digest),
        (&Method::POST, "/api/v4/logs/clean") => Some(LogsRoute::Clean),
        (&Method::POST, "/api/v4/logs/compress") => Some(LogsRoute::Compress),
        (&Method::POST, "/api/v4/logs/client") => Some(LogsRoute::ClientRelay),
        (&Method::GET | &Method::HEAD, "/api/v4/logs/diagnostics") => Some(LogsRoute::Diagnostics),
        (&Method::POST, "/api/v4/messages/cost") => Some(LogsRoute::MessageCost),
        (&Method::POST, "/api/v4/messages/cost/batch") => Some(LogsRoute::MessageCostBatch),
        (&Method::POST, "/api/v4/messages/extract-file-changes") => {
            Some(LogsRoute::ExtractFileChanges)
        }
        (&Method::POST, "/api/v4/messages/extract-file-changes/batch") => {
            Some(LogsRoute::ExtractFileChangesBatch)
        }
        (&Method::POST, "/api/v4/text/detect-language") => Some(LogsRoute::DetectLanguage),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            LogsRoute::Clean
                | LogsRoute::Compress
                | LogsRoute::ClientRelay
                | LogsRoute::MessageCost
                | LogsRoute::MessageCostBatch
                | LogsRoute::ExtractFileChanges
                | LogsRoute::ExtractFileChangesBatch
                | LogsRoute::DetectLanguage
        )
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        LogsRoute::Aggregates => {
            handle_aggregates(routes, method, path, query, headers, request_id).await
        }
        LogsRoute::Digest => {
            handle_digest(
                routes, method, path, query, headers, principal, request_id, owner_id,
            )
            .await
        }
        LogsRoute::Clean => handle_clean(method, path, headers, body, request_id),
        LogsRoute::Compress => handle_compress(method, path, headers, body, request_id),
        LogsRoute::MessageCost => {
            handle_message_cost(routes, method, path, headers, body, principal, request_id).await
        }
        LogsRoute::MessageCostBatch => {
            handle_message_cost_batch(routes, method, path, headers, body, principal, request_id)
                .await
        }
        LogsRoute::ClientRelay => {
            handle_client_relay(routes, method, path, headers, body, request_id).await
        }
        LogsRoute::Diagnostics => {
            handle_diagnostics(routes, method, path, query, headers, principal, request_id).await
        }
        LogsRoute::ExtractFileChanges => {
            handle_extract_file_changes(method, path, headers, body, request_id)
        }
        LogsRoute::ExtractFileChangesBatch => {
            handle_extract_file_changes_batch(method, path, headers, body, request_id)
        }
        LogsRoute::DetectLanguage => {
            handle_detect_language(method, path, headers, body, request_id)
        }
    }
}
