//! Real daily project & staff payroll projection for the Tofu Office:
//! `GET` / `HEAD` `/api/v4/router/office/payroll[?date=YYYY-MM-DD]`
//!
//! Aggregates owner-scoped daily LLM spend from real stored `conversation.turn_usage`
//! rows priced through the shared `pricing::compute_cost` engine, grouped by
//! department (bound projects, Global Router, Watchdog, and personal/direct chats)
//! and individual staff member (Lead + Workers).
//!
//! Performance: queries only conversations updated on or after the requested local
//! day's midnight (`updated_at_gte`), batches `conversation.turn_usage` reads in
//! `TURN_USAGE_BATCH_SIZE` chunks, and caches compiled per-conversation daily totals
//! under an exact `(rev, updated_at, usd_to_cny)` invalidation stamp so unchanged
//! conversations are never rescanned.

use super::{
    coordination_binding_page_with_limit, normalize_project_path, router_home_location,
    watchdog_location, RECORD_LIST_PROTOCOL_MAX_PAGE,
};
use crate::auth::AuthContext;
use crate::routes::oauth_accounts::TURN_USAGE_BATCH_SIZE;
use crate::routes::{
    civil_from_unix_secs, local_now, local_utc_offset_seconds, pricing, query_param,
    require_owner_id, unix_secs_from_civil, v4_bad_request, v4_conditional_read_response,
    v4_storage_problem, v4_unauthorized, CivilDateTime, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tofu_oauth::account_usage::MAX_CONVERSATIONS;

const PAYROLL_CONTRACT: &str = "tofu.office-payroll/v1";
const PERSONAL_DEPARTMENT_KEY: &str = "__personal__";

/// Durable exact-invalidation daily cost & payroll projection namespace shared
/// by `/api/v4/router/office/payroll` and `/api/v4/daily-report/calendar/*`
/// across TofuDB, SQLite, and PostgreSQL (`record.get` / `record.put` / `record.list`).
pub(in crate::routes) const PAYROLL_DAY_PROJECTION_NAMESPACE: &str =
    "office.payroll.day_projection.v1";

/// Existing storage protocol document limit (`MAX_LEGACY_DOCUMENT_BYTES` in
/// `contracts/tofudb_ir_v1.json`: 8 MiB).
const MAX_PERSISTED_PROJECTION_BYTES: usize = 8 * 1024 * 1024;
pub(in crate::routes) const PROJECTION_SCHEMA_VERSION: u32 = 3;

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::routes) struct RevisionStamp {
    pub(in crate::routes) rev: u64,
    pub(in crate::routes) updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(in crate::routes) struct ModelTotals {
    #[serde(rename = "cc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cost_cny: f64,
    #[serde(rename = "cu", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cost_usd: f64,
    #[serde(rename = "tk", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) tokens: i64,
    #[serde(rename = "ar", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) rounds: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(in crate::routes) struct ConvDayTotals {
    #[serde(rename = "cc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cost_cny: f64,
    #[serde(rename = "cu", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cost_usd: f64,
    #[serde(rename = "sc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cache_savings_cny: f64,
    #[serde(rename = "su", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cache_savings_usd: f64,
    #[serde(rename = "in", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) input_tokens: i64,
    #[serde(rename = "out", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) output_tokens: i64,
    #[serde(rename = "cr", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) cache_read_tokens: i64,
    #[serde(rename = "cw", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) cache_write_tokens: i64,
    #[serde(rename = "cw1", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) cache_write_1h_tokens: i64,
    #[serde(rename = "th", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) thinking_tokens: i64,
    #[serde(rename = "tu", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) turns: i64,
    #[serde(rename = "ar", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) api_rounds: i64,
    #[serde(rename = "ic", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) input_cost_cny: f64,
    #[serde(rename = "oc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) output_cost_cny: f64,
    #[serde(rename = "crc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cache_read_cost_cny: f64,
    #[serde(rename = "cwc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) cache_write_cost_cny: f64,
    #[serde(rename = "fb", default, skip_serializing_if = "is_false")]
    pub(in crate::routes) used_fallback_rates: bool,
    #[serde(rename = "scc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) subscription_cost_cny: f64,
    #[serde(rename = "scu", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) subscription_cost_usd: f64,
    #[serde(rename = "acc", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) api_cash_cost_cny: f64,
    #[serde(rename = "acu", default, skip_serializing_if = "is_zero_f64")]
    pub(in crate::routes) api_cash_cost_usd: f64,
    #[serde(rename = "sr", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) subscription_rounds: i64,
    #[serde(rename = "acr", default, skip_serializing_if = "is_zero_i64")]
    pub(in crate::routes) api_cash_rounds: i64,
    #[serde(rename = "m", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(in crate::routes) models: BTreeMap<String, ModelTotals>,
}

impl ConvDayTotals {
    pub(in crate::routes) fn total_tokens(&self) -> i64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub(in crate::routes) fn component_cost_cny(&self) -> f64 {
        self.input_cost_cny
            + self.output_cost_cny
            + self.cache_read_cost_cny
            + self.cache_write_cost_cny
    }

    pub(in crate::routes) fn is_empty(&self) -> bool {
        self.turns == 0
            && self.api_rounds == 0
            && self.total_tokens() == 0
            && self.cost_cny <= 0.0
            && self.component_cost_cny() <= 0.0
    }

    fn primary_model(&self) -> String {
        self.models
            .iter()
            .max_by(|(ma, a), (mb, b)| {
                a.cost_cny
                    .total_cmp(&b.cost_cny)
                    .then_with(|| a.tokens.cmp(&b.tokens))
                    .then_with(|| mb.cmp(ma))
            })
            .map(|(m, _)| m.clone())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::routes) struct PersistedConvEntry {
    pub(in crate::routes) r: u64,
    pub(in crate::routes) u: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::routes) t: Option<ConvDayTotals>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::routes) struct PersistedDayProjection {
    v: u32,
    #[serde(rename = "ownerId")]
    pub(in crate::routes) owner_id: i64,
    pub(in crate::routes) date: String,
    #[serde(rename = "dayStartMs")]
    pub(in crate::routes) day_start_ms: i64,
    #[serde(rename = "dayEndMs")]
    pub(in crate::routes) day_end_ms: i64,
    #[serde(rename = "pricingHash")]
    pub(in crate::routes) pricing_hash: String,
    #[serde(default)]
    pub(in crate::routes) entries: BTreeMap<String, PersistedConvEntry>,
}

impl PersistedDayProjection {
    pub(in crate::routes) fn new(
        owner_id: i64,
        date: String,
        day_start_ms: i64,
        day_end_ms: i64,
        pricing_hash: String,
        entries: BTreeMap<String, PersistedConvEntry>,
    ) -> Self {
        Self {
            v: PROJECTION_SCHEMA_VERSION,
            owner_id,
            date,
            day_start_ms,
            day_end_ms,
            pricing_hash,
            entries,
        }
    }

    pub(in crate::routes) fn matches_scope(
        &self,
        owner_id: i64,
        date: &str,
        day_start_ms: i64,
        day_end_ms: i64,
        pricing_hash: &str,
    ) -> bool {
        self.v == PROJECTION_SCHEMA_VERSION
            && self.owner_id == owner_id
            && self.date == date
            && self.day_start_ms == day_start_ms
            && self.day_end_ms == day_end_ms
            && self.pricing_hash == pricing_hash
    }
}

pub(in crate::routes) fn day_projection_key(owner_id: i64, date_str: &str) -> String {
    format!("{owner_id}:{date_str}")
}

fn build_day_projection_get_payload(owner_id: i64, date_str: &str) -> Map<String, Value> {
    let key = day_projection_key(owner_id, date_str);
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAYROLL_DAY_PROJECTION_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload
}

fn parse_persisted_day_projection_response(
    raw: Result<Value, RouteStorageError>,
) -> Option<(i64, Option<PersistedDayProjection>)> {
    match raw {
        Ok(Value::Null) => Some((0, None)),
        Ok(Value::Object(row)) => {
            let version = row.get("version").and_then(Value::as_i64).unwrap_or(0);
            let parsed = row
                .get("value")
                .and_then(|v| serde_json::from_value::<PersistedDayProjection>(v.clone()).ok());
            Some((version, parsed))
        }
        Ok(_) => Some((0, None)),
        Err(_) => None,
    }
}

/// Fetch one persisted daily projection record and its storage version (`0` if absent).
/// Returns `None` only when storage itself returned an error so callers can
/// degrade gracefully without attempting blind writes.
pub(in crate::routes) async fn load_persisted_day_projection(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
) -> Option<(i64, Option<PersistedDayProjection>)> {
    let payload = build_day_projection_get_payload(owner_id, date_str);
    parse_persisted_day_projection_response(routes.query("record.get", payload).await)
}

async fn load_persisted_day_projection_via_store(
    store: &Arc<dyn crate::routes::ApiStoragePort>,
    owner_id: i64,
    date_str: &str,
) -> Option<(i64, Option<PersistedDayProjection>)> {
    let payload = build_day_projection_get_payload(owner_id, date_str);
    parse_persisted_day_projection_response(
        crate::routes::storage_port::port_query_async(store, "record.get", payload).await,
    )
}

/// Load all persisted daily projections for `(owner_id, year, month)` in one
/// `record.list` prefix query. Returns `(day_num -> (version, Option<PersistedDayProjection>))`.
pub(in crate::routes) async fn list_month_day_projections(
    routes: &NativeRoutes,
    owner_id: i64,
    year: i32,
    month: u32,
) -> Option<BTreeMap<u32, (i64, Option<PersistedDayProjection>)>> {
    let prefix = format!("{owner_id}:{year:04}-{month:02}-");
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAYROLL_DAY_PROJECTION_NAMESPACE.to_owned()),
    );
    payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    payload.insert("limit".to_owned(), Value::from(64));
    payload.insert("include_value".to_owned(), Value::Bool(true));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let raw = routes.query("record.list", payload).await.ok()?;
    let rows = match raw {
        Value::Array(items) => items,
        Value::Null => return Some(BTreeMap::new()),
        _ => return Some(BTreeMap::new()),
    };
    let mut out = BTreeMap::new();
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(day_str) = key.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(day) = day_str.parse::<u32>() else {
            continue;
        };
        if !(1..=31).contains(&day) {
            continue;
        }
        let version = row.get("version").and_then(Value::as_i64).unwrap_or(0);
        let parsed = row
            .get("value")
            .and_then(|v| serde_json::from_value::<PersistedDayProjection>(v.clone()).ok());
        out.insert(day, (version, parsed));
    }
    Some(out)
}

/// Streaming `io::Write` sink that counts encoded JSON bytes and computes
/// SHA-256 in a single pass without allocating a multi-MB `Vec<u8>` buffer.
struct CountingSha256 {
    hasher: sha2::Sha256,
    len: usize,
}

impl CountingSha256 {
    fn new() -> Self {
        Self {
            hasher: <sha2::Sha256 as sha2::Digest>::new(),
            len: 0,
        }
    }

    fn finish_hex16(self) -> (usize, String) {
        let full = hex::encode(sha2::Digest::finalize(self.hasher));
        (self.len, full[..16].to_owned())
    }
}

impl std::io::Write for CountingSha256 {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(&mut self.hasher, buf);
        self.len = self.len.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn prepare_persisted_projection_put(
    doc: &PersistedDayProjection,
    expected_version: i64,
) -> Option<(Map<String, Value>, String)> {
    let value = serde_json::to_value(doc).ok()?;
    let mut counter = CountingSha256::new();
    serde_json::to_writer(&mut counter, &value).ok()?;
    let (encoded_len, digest) = counter.finish_hex16();
    if encoded_len > MAX_PERSISTED_PROJECTION_BYTES {
        return None;
    }
    let key = day_projection_key(doc.owner_id, &doc.date);
    let cmd_id = format!("payroll-proj:{key}:{expected_version}:{digest}");
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(PAYROLL_DAY_PROJECTION_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert("user_id".to_owned(), Value::from(doc.owner_id));
    put_payload.insert("value".to_owned(), value);
    put_payload.insert("expected_version".to_owned(), Value::from(expected_version));
    Some((put_payload, cmd_id))
}

/// Persist a validated daily projection via `record.put` with CAS `expected_version`.
/// Skips silently if encoded JSON exceeds `MAX_LEGACY_DOCUMENT_BYTES` (8 MiB)
/// and ignores `database_conflict` cleanly since the next read reconciles stamps.
pub(in crate::routes) async fn save_persisted_day_projection(
    routes: &NativeRoutes,
    doc: &PersistedDayProjection,
    expected_version: i64,
) -> Option<i64> {
    let (put_payload, cmd_id) = prepare_persisted_projection_put(doc, expected_version)?;
    match routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        Ok(stored) => stored
            .get("version")
            .and_then(Value::as_i64)
            .or(Some(expected_version + 1)),
        Err(_) => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PersistOutcome {
    Saved(i64),
    Conflict,
    SkippedOrFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PersistSyncUpdate {
    version: i64,
    saved: bool,
}

async fn save_persisted_day_projection_via_store(
    store: &Arc<dyn crate::routes::ApiStoragePort>,
    doc: &PersistedDayProjection,
    expected_version: i64,
) -> PersistOutcome {
    let Some((put_payload, cmd_id)) = prepare_persisted_projection_put(doc, expected_version)
    else {
        return PersistOutcome::SkippedOrFailed;
    };
    match crate::routes::storage_port::port_command_async(
        store,
        "record.put",
        put_payload,
        Some(cmd_id),
    )
    .await
    {
        Ok(stored) => PersistOutcome::Saved(
            stored
                .get("version")
                .and_then(Value::as_i64)
                .unwrap_or(expected_version + 1),
        ),
        Err(err) if err.code == "database_conflict" => PersistOutcome::Conflict,
        Err(_) => PersistOutcome::SkippedOrFailed,
    }
}

fn merge_persisted_entries(
    local: &mut BTreeMap<String, PersistedConvEntry>,
    remote: BTreeMap<String, PersistedConvEntry>,
    pruned_ids: &HashSet<String>,
) {
    for (conv_id, remote_entry) in remote {
        match local.get_mut(&conv_id) {
            Some(local_entry) => {
                if (remote_entry.r, remote_entry.u) > (local_entry.r, local_entry.u) {
                    *local_entry = remote_entry;
                }
            }
            None if !pruned_ids.contains(&conv_id) => {
                local.insert(conv_id, remote_entry);
            }
            None => {}
        }
    }
}

async fn persist_day_projection_via_store(
    store: &Arc<dyn crate::routes::ApiStoragePort>,
    mut doc: PersistedDayProjection,
    mut expected_ver: i64,
    pruned_ids: &HashSet<String>,
) -> Option<PersistSyncUpdate> {
    let max_retries = crate::project_dispatch_service::MAX_HEAD_CAS_RETRIES;
    let mut latest_observed_version: Option<i64> = None;
    for attempt in 0..=max_retries {
        match save_persisted_day_projection_via_store(store, &doc, expected_ver).await {
            PersistOutcome::Saved(new_ver) => {
                return Some(PersistSyncUpdate {
                    version: new_ver,
                    saved: true,
                });
            }
            PersistOutcome::SkippedOrFailed => break,
            PersistOutcome::Conflict => {
                let Some((remote_ver, remote_doc)) =
                    load_persisted_day_projection_via_store(store, doc.owner_id, &doc.date).await
                else {
                    break;
                };
                latest_observed_version = Some(remote_ver);
                if let Some(remote) = remote_doc {
                    if remote.matches_scope(
                        doc.owner_id,
                        &doc.date,
                        doc.day_start_ms,
                        doc.day_end_ms,
                        &doc.pricing_hash,
                    ) {
                        merge_persisted_entries(&mut doc.entries, remote.entries, pruned_ids);
                    }
                }
                if remote_ver == expected_ver || attempt == max_retries {
                    break;
                }
                expected_ver = remote_ver;
            }
        }
    }
    latest_observed_version.map(|version| PersistSyncUpdate {
        version,
        saved: false,
    })
}

#[derive(Default)]
struct DayCacheState {
    pricing_hash: String,
    day_start_ms: i64,
    day_end_ms: i64,
    hydrated: bool,
    had_persisted_record: bool,
    persisted_version: Option<i64>,
    entries: HashMap<String, (RevisionStamp, ConvDayTotals)>,
}

#[derive(Default)]
struct OwnerPayrollState {
    /// Cached per-conversation daily totals for the active local date and the
    /// most recently inspected historical date (if different).
    by_date: HashMap<String, DayCacheState>,
}

/// Instance-scoped exact-invalidation cache + per-owner single-flight gate for
/// `/api/v4/router/office/payroll`.
#[derive(Default)]
pub(in crate::routes) struct OfficePayrollCache {
    gates: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<OwnerPayrollState>>>>,
    pending_persists: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl OfficePayrollCache {
    fn owner_gate(&self, owner: i64) -> Arc<tokio::sync::Mutex<OwnerPayrollState>> {
        let mut guard = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(guard.entry(owner).or_default())
    }

    fn track_persist(&self, handle: tokio::task::JoinHandle<()>) {
        let mut guard = self
            .pending_persists
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|h| !h.is_finished());
        guard.push(handle);
    }

    pub(in crate::routes) async fn flush_pending(&self) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = self
                .pending_persists
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_iso_date(date_str: &str) -> Option<(i32, u32, u32)> {
    let bytes = date_str.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: i32 = date_str[0..4].parse().ok()?;
    let m: u32 = date_str[5..7].parse().ok()?;
    let d: u32 = date_str[8..10].parse().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let max_d = days_in_month(y, m);
    if !(1..=max_d).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn shift_date_days(y: i32, m: u32, d: u32, delta_days: i64) -> (i32, u32, u32) {
    let midnight = CivilDateTime {
        year: y,
        month: m,
        day: d,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let shifted_secs = unix_secs_from_civil(&midnight) + delta_days * 86_400;
    let dt = civil_from_unix_secs(shifted_secs, 0);
    (dt.year, dt.month, dt.day)
}

fn local_midnight_ms(y: i32, m: u32, d: u32) -> i64 {
    let wall = CivilDateTime {
        year: y,
        month: m,
        day: d,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let wall_secs = unix_secs_from_civil(&wall);
    let approx_off = local_utc_offset_seconds(wall_secs);
    let utc_guess = wall_secs - approx_off;
    let refined_off = local_utc_offset_seconds(utc_guess);
    (wall_secs - refined_off) * 1000
}

fn round4(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10_000.0).round_ties_even() / 10_000.0
}

fn cache_hit_rate(input_tokens: i64, cache_read_tokens: i64, cache_write_tokens: i64) -> f64 {
    let denom = input_tokens
        .saturating_add(cache_read_tokens)
        .saturating_add(cache_write_tokens);
    if denom <= 0 {
        0.0
    } else {
        round4((cache_read_tokens as f64 / denom as f64).clamp(0.0, 1.0))
    }
}

pub(in crate::routes) fn extract_revision_stamp(row: &Value) -> Option<RevisionStamp> {
    let meta = row.get("metadata").and_then(Value::as_object);
    let rev = row
        .get("rev")
        .or_else(|| row.get("revision"))
        .or_else(|| meta.and_then(|m| m.get("rev").or_else(|| m.get("revision"))))
        .and_then(Value::as_u64)?;
    let updated_at = row
        .get("updatedAt")
        .or_else(|| row.get("updated_at"))
        .or_else(|| meta.and_then(|m| m.get("updatedAt").or_else(|| m.get("updated_at"))))
        .and_then(Value::as_i64)
        .filter(|&ts| ts > 0)?;
    Some(RevisionStamp { rev, updated_at })
}

pub(in crate::routes) fn row_is_provably_empty(row: &Value) -> bool {
    let meta = row.get("metadata").and_then(Value::as_object);
    let count = row
        .get("msg_count")
        .or_else(|| row.get("msgCount"))
        .or_else(|| row.get("message_count"))
        .or_else(|| {
            meta.and_then(|m| {
                m.get("msg_count")
                    .or_else(|| m.get("msgCount"))
                    .or_else(|| m.get("message_count"))
            })
        })
        .and_then(Value::as_u64);
    count == Some(0)
}

pub(in crate::routes) fn resolve_legacy_preset_model(raw: &str) -> &str {
    match raw {
        "qwen" | "low" => "qwen3.5-plus",
        "gemini" | "gemini_flash" => "gemini-3-flash-preview",
        "minimax" => "MiniMax-M2.7",
        "doubao" => "Doubao-Seed-2.0-pro",
        "opus" | "medium" | "high" | "xhigh" | "max" => "aws.claude-opus-4.7",
        other => other,
    }
}

fn non_empty_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for &k in keys {
        if let Some(s) = obj
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn json_f64(val: Option<&Value>) -> f64 {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

fn json_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u.min(i64::MAX as u64) as i64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.clamp(0.0, i64::MAX as f64) as i64)
            })
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

fn add_priced_cost_struct(totals: &mut ConvDayTotals, model: &str, c: &pricing::ComputedCost) {
    let cost_cny = c.cost_cny.max(0.0);
    let cost_usd = c.cost_usd.max(0.0);
    let cache_savings_cny = c.cache_savings_cny.max(0.0);
    let cache_savings_usd = c.cache_savings_usd.max(0.0);
    let inp = c.input_tokens.max(0);
    let out = c.output_tokens.max(0);
    let cw = c.cache_write_tokens.max(0);
    let cw1 = c.cache_write_1h_tokens.max(0);
    let cr = c.cache_read_tokens.max(0);
    let think = c.thinking_tokens.max(0);

    let in_cny = c.input_cost_cny.max(0.0);
    let out_cny = c.output_cost_cny.max(0.0);
    let cr_cny = c.cache_read_cost_cny.max(0.0);
    let cw_cny = c.cache_write_cost_cny.max(0.0);
    let comp = in_cny + out_cny + cr_cny + cw_cny;

    totals.cost_cny += cost_cny;
    totals.cost_usd += cost_usd;
    totals.cache_savings_cny += cache_savings_cny;
    totals.cache_savings_usd += cache_savings_usd;
    totals.input_tokens = totals.input_tokens.saturating_add(inp);
    totals.output_tokens = totals.output_tokens.saturating_add(out);
    totals.cache_write_tokens = totals.cache_write_tokens.saturating_add(cw);
    totals.cache_write_1h_tokens = totals.cache_write_1h_tokens.saturating_add(cw1);
    totals.cache_read_tokens = totals.cache_read_tokens.saturating_add(cr);
    totals.thinking_tokens = totals.thinking_tokens.saturating_add(think);
    totals.api_rounds = totals.api_rounds.saturating_add(1);
    if comp > 0.0 {
        totals.input_cost_cny += in_cny;
        totals.output_cost_cny += out_cny;
        totals.cache_read_cost_cny += cr_cny;
        totals.cache_write_cost_cny += cw_cny;
    } else if cost_cny > 0.0 {
        totals.input_cost_cny += cost_cny;
    }
    if c.pricing_source == "default_estimate" {
        totals.used_fallback_rates = true;
    }

    let model_key = if model.is_empty() { "unknown" } else { model };
    let entry = totals.models.entry(model_key.to_owned()).or_default();
    entry.cost_cny += cost_cny;
    entry.cost_usd += cost_usd;
    entry.tokens = entry.tokens.saturating_add(
        inp.saturating_add(out)
            .saturating_add(cw)
            .saturating_add(cr),
    );
    entry.rounds = entry.rounds.saturating_add(1);
}

fn add_fallback_recorded_cost(
    totals: &mut ConvDayTotals,
    model: &str,
    recorded: &Map<String, Value>,
    usd_to_cny: f64,
) -> bool {
    let mut cost_cny = json_f64(recorded.get("costCny")).max(0.0);
    let mut cost_usd = json_f64(recorded.get("costUsd")).max(0.0);
    if cost_cny == 0.0 && cost_usd > 0.0 {
        cost_cny = cost_usd * usd_to_cny;
    } else if cost_usd == 0.0 && cost_cny > 0.0 && usd_to_cny > 0.0 {
        cost_usd = cost_cny / usd_to_cny;
    }
    let inp = json_i64(recorded.get("inputTokens"));
    let out = json_i64(recorded.get("outputTokens"));
    let cw = json_i64(recorded.get("cacheWriteTokens"));
    let cr = json_i64(recorded.get("cacheReadTokens"));
    let think = json_i64(recorded.get("thinkingTokens"));
    if cost_cny <= 0.0 && cost_usd <= 0.0 && inp == 0 && out == 0 && cw == 0 && cr == 0 {
        return false;
    }
    let cache_savings_cny = json_f64(recorded.get("cacheSavingsCny")).max(0.0);
    let cache_savings_usd = json_f64(recorded.get("cacheSavingsUsd")).max(0.0);
    let in_cny = json_f64(recorded.get("inputCostCny")).max(0.0);
    let out_cny = json_f64(recorded.get("outputCostCny")).max(0.0);
    let cr_cny = json_f64(recorded.get("cacheReadCostCny")).max(0.0);
    let cw_cny = json_f64(recorded.get("cacheWriteCostCny")).max(0.0);
    let comp = in_cny + out_cny + cr_cny + cw_cny;

    totals.cost_cny += cost_cny;
    totals.cost_usd += cost_usd;
    totals.cache_savings_cny += cache_savings_cny;
    totals.cache_savings_usd += cache_savings_usd;
    totals.input_tokens = totals.input_tokens.saturating_add(inp);
    totals.output_tokens = totals.output_tokens.saturating_add(out);
    totals.cache_write_tokens = totals.cache_write_tokens.saturating_add(cw);
    totals.cache_read_tokens = totals.cache_read_tokens.saturating_add(cr);
    totals.thinking_tokens = totals.thinking_tokens.saturating_add(think);
    totals.api_rounds = totals.api_rounds.saturating_add(1);
    if comp > 0.0 {
        totals.input_cost_cny += in_cny;
        totals.output_cost_cny += out_cny;
        totals.cache_read_cost_cny += cr_cny;
        totals.cache_write_cost_cny += cw_cny;
    } else if cost_cny > 0.0 {
        totals.input_cost_cny += cost_cny;
    }

    let model_key = if model.is_empty() { "unknown" } else { model };
    let entry = totals.models.entry(model_key.to_owned()).or_default();
    entry.cost_cny += cost_cny;
    entry.cost_usd += cost_usd;
    entry.tokens = entry.tokens.saturating_add(
        inp.saturating_add(out)
            .saturating_add(cw)
            .saturating_add(cr),
    );
    entry.rounds = entry.rounds.saturating_add(1);
    true
}

fn is_subscription_billing_round(
    round_or_turn: &Map<String, Value>,
    provider: Option<&str>,
    plan_ids: &std::collections::BTreeSet<String>,
) -> bool {
    if non_empty_str(
        round_or_turn,
        &["subscriptionProvider", "subscription_provider"],
    )
    .is_some()
    {
        return true;
    }
    if let Some(disp) = round_or_turn
        .get("usage")
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object)
    {
        if non_empty_str(disp, &["subscription_provider", "subscriptionProvider"]).is_some() {
            return true;
        }
    }
    if let Some(pid) = provider {
        let (role, _) = tofu_model_routing::subscriptions::classify_provider(pid, plan_ids);
        if matches!(
            role,
            tofu_model_routing::subscriptions::ProviderRole::SubscriptionPrimary
        ) {
            return true;
        }
        let lower = pid.trim().to_ascii_lowercase();
        if lower.starts_with("oauth_") || lower.starts_with("local_cli:") {
            return true;
        }
    }
    false
}

fn record_billing_channel(
    totals: &mut ConvDayTotals,
    is_subscription: bool,
    cost_cny: f64,
    cost_usd: f64,
) {
    let cny = if cost_cny.is_finite() && cost_cny > 0.0 {
        cost_cny
    } else {
        0.0
    };
    let usd = if cost_usd.is_finite() && cost_usd > 0.0 {
        cost_usd
    } else {
        0.0
    };
    if is_subscription {
        totals.subscription_cost_cny += cny;
        totals.subscription_cost_usd += usd;
        totals.subscription_rounds = totals.subscription_rounds.saturating_add(1);
    } else {
        totals.api_cash_cost_cny += cny;
        totals.api_cash_cost_usd += usd;
        totals.api_cash_rounds = totals.api_cash_rounds.saturating_add(1);
    }
}

/// Price a single `apiRounds` entry (when `fallback_usd_to_cny` is `Some`) or
/// turn-level usage row (when `None`) and attribute both its totals and v3
/// subscription-vs-API-cash billing channel split into `totals`.
pub(in crate::routes) fn attribute_round_cost(
    totals: &mut ConvDayTotals,
    round_or_turn: &Map<String, Value>,
    model: &str,
    provider: Option<&str>,
    pricing_data: &Map<String, Value>,
    fallback_usd_to_cny: Option<f64>,
    plan_ids: &BTreeSet<String>,
) -> bool {
    let priced = round_or_turn
        .get("usage")
        .and_then(Value::as_object)
        .filter(|u| !u.is_empty())
        .and_then(|usage| pricing::compute_cost_struct(usage, model, provider, pricing_data));
    if let Some(cost) = priced {
        let is_sub = is_subscription_billing_round(round_or_turn, provider, plan_ids);
        add_priced_cost_struct(totals, model, &cost);
        record_billing_channel(totals, is_sub, cost.cost_cny, cost.cost_usd);
        return true;
    }
    let Some(usd_to_cny) = fallback_usd_to_cny else {
        return false;
    };
    let Some(recorded) = round_or_turn.get("cost").and_then(Value::as_object) else {
        return false;
    };
    let prev_cny = totals.cost_cny;
    let prev_usd = totals.cost_usd;
    if add_fallback_recorded_cost(totals, model, recorded, usd_to_cny) {
        let is_sub = is_subscription_billing_round(round_or_turn, provider, plan_ids);
        let delta_cny = totals.cost_cny - prev_cny;
        let delta_usd = totals.cost_usd - prev_usd;
        record_billing_channel(totals, is_sub, delta_cny, delta_usd);
        return true;
    }
    false
}

/// Price one conversation's `conversation.turn_usage` rows for a single local day
/// without double-counting turns that carry per-round `apiRounds` receipts.
pub(in crate::routes) fn compile_turns_day_cost(
    turns: &[Value],
    conv_fallback_model: &str,
    pricing_data: &Map<String, Value>,
    usd_to_cny: f64,
    plan_ids: &BTreeSet<String>,
) -> ConvDayTotals {
    let mut totals = ConvDayTotals::default();
    for turn in turns {
        let Some(turn_obj) = turn.as_object() else {
            continue;
        };
        let turn_model = resolve_legacy_preset_model(
            non_empty_str(turn_obj, &["model", "preset"]).unwrap_or(conv_fallback_model),
        );
        let turn_provider = non_empty_str(turn_obj, &["providerId", "provider_id"]);
        let mut turn_counted = false;

        if let Some(rounds) = turn_obj.get("apiRounds").and_then(Value::as_array) {
            for round in rounds {
                let Some(round_obj) = round.as_object() else {
                    continue;
                };
                let model = resolve_legacy_preset_model(
                    non_empty_str(round_obj, &["model"]).unwrap_or(turn_model),
                );
                let provider =
                    non_empty_str(round_obj, &["providerId", "provider_id"]).or(turn_provider);
                if attribute_round_cost(
                    &mut totals,
                    round_obj,
                    model,
                    provider,
                    pricing_data,
                    Some(usd_to_cny),
                    plan_ids,
                ) {
                    turn_counted = true;
                }
            }
        }

        if !turn_counted
            && attribute_round_cost(
                &mut totals,
                turn_obj,
                turn_model,
                turn_provider,
                pricing_data,
                None,
                plan_ids,
            )
        {
            turn_counted = true;
        }

        if turn_counted {
            totals.turns = totals.turns.saturating_add(1);
        }
    }
    totals
}

struct BindingDirectory {
    router_path: String,
    router_conv: String,
    watchdog_path: String,
    watchdog_conv: String,
    /// normalized project path -> coordinator conversation id
    by_project: HashMap<String, String>,
    /// coordinator conversation id -> normalized project path
    by_coordinator: HashMap<String, String>,
}

async fn load_binding_directory(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<BindingDirectory, RouteStorageError> {
    let router_path = normalize_project_path(&router_home_location(routes, owner_id));
    let watchdog_path = normalize_project_path(&watchdog_location(routes, owner_id));
    let mut dir = BindingDirectory {
        router_path,
        router_conv: String::new(),
        watchdog_path,
        watchdog_conv: String::new(),
        by_project: HashMap::new(),
        by_coordinator: HashMap::new(),
    };
    let mut after_key = String::new();
    loop {
        let rows = coordination_binding_page_with_limit(
            routes,
            owner_id,
            &after_key,
            RECORD_LIST_PROTOCOL_MAX_PAGE,
        )
        .await?;
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for row in &rows {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            let raw_project = val.get("projectPath").and_then(Value::as_str).unwrap_or("");
            let conv_id = val
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if raw_project.is_empty() || conv_id.is_empty() {
                continue;
            }
            let project = normalize_project_path(raw_project);
            if project == dir.watchdog_path {
                dir.watchdog_conv = conv_id.to_owned();
            } else if project == dir.router_path {
                dir.router_conv = conv_id.to_owned();
            } else {
                dir.by_project.insert(project.clone(), conv_id.to_owned());
                dir.by_coordinator.insert(conv_id.to_owned(), project);
            }
        }
        if count < RECORD_LIST_PROTOCOL_MAX_PAGE || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }
    Ok(dir)
}

struct ConvAttribution {
    conv_id: String,
    title: String,
    dept_key: String,
    dept_kind: &'static str,
    coordinator_id: Option<String>,
    is_lead: bool,
}

fn attribute_conversation(row: &Value, bindings: &BindingDirectory) -> Option<ConvAttribution> {
    let meta = row
        .get("metadata")
        .and_then(Value::as_object)
        .or_else(|| row.as_object())?;
    let conv_id = meta
        .get("id")
        .or_else(|| row.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let title = meta
        .get("title")
        .or_else(|| row.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let settings = meta
        .get("settings")
        .and_then(Value::as_object)
        .or_else(|| row.get("settings").and_then(Value::as_object));
    let coord_id = settings
        .and_then(|s| {
            s.get("coordinatorId")
                .or_else(|| s.get("_coordinatorSource"))
                .or_else(|| s.get("parentConversationId"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let raw_project = settings
        .and_then(|s| {
            s.get("canonicalProjectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    s.get("projectPath")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                })
                .or_else(|| {
                    s.get("projectPaths")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                })
        })
        .unwrap_or("");
    let norm_project = if raw_project.is_empty() {
        String::new()
    } else {
        normalize_project_path(raw_project)
    };

    if (!bindings.watchdog_conv.is_empty()
        && (conv_id == bindings.watchdog_conv || coord_id == bindings.watchdog_conv))
        || (!norm_project.is_empty() && norm_project == bindings.watchdog_path)
    {
        let cid = (!bindings.watchdog_conv.is_empty()).then(|| bindings.watchdog_conv.clone());
        let is_lead = cid.as_deref() == Some(conv_id.as_str());
        return Some(ConvAttribution {
            conv_id,
            title,
            dept_key: bindings.watchdog_path.clone(),
            dept_kind: "watchdog",
            coordinator_id: cid,
            is_lead,
        });
    }

    if (!bindings.router_conv.is_empty()
        && (conv_id == bindings.router_conv || coord_id == bindings.router_conv))
        || (!norm_project.is_empty() && norm_project == bindings.router_path)
    {
        let cid = (!bindings.router_conv.is_empty()).then(|| bindings.router_conv.clone());
        let is_lead = cid.as_deref() == Some(conv_id.as_str());
        return Some(ConvAttribution {
            conv_id,
            title,
            dept_key: bindings.router_path.clone(),
            dept_kind: "router",
            coordinator_id: cid,
            is_lead,
        });
    }

    if let Some(bound_proj) = bindings.by_coordinator.get(&conv_id) {
        return Some(ConvAttribution {
            conv_id: conv_id.clone(),
            title,
            dept_key: bound_proj.clone(),
            dept_kind: "project",
            coordinator_id: Some(conv_id),
            is_lead: true,
        });
    }

    if !coord_id.is_empty() {
        if let Some(bound_proj) = bindings.by_coordinator.get(coord_id) {
            return Some(ConvAttribution {
                conv_id,
                title,
                dept_key: bound_proj.clone(),
                dept_kind: "project",
                coordinator_id: Some(coord_id.to_owned()),
                is_lead: false,
            });
        }
    }

    if !norm_project.is_empty() {
        let bound_cid = bindings.by_project.get(&norm_project).cloned();
        let is_lead = bound_cid.as_deref() == Some(conv_id.as_str());
        return Some(ConvAttribution {
            conv_id,
            title,
            dept_key: norm_project,
            dept_kind: "project",
            coordinator_id: bound_cid,
            is_lead,
        });
    }

    Some(ConvAttribution {
        conv_id,
        title,
        dept_key: PERSONAL_DEPARTMENT_KEY.to_owned(),
        dept_kind: "personal",
        coordinator_id: None,
        is_lead: false,
    })
}

struct DeptAccum {
    key: String,
    kind: &'static str,
    coordinator_id: Option<String>,
    totals: ConvDayTotals,
    staff: Vec<Value>,
}

pub(super) async fn handle_router_office_payroll(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    let today = local_now();
    let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);
    let requested_date = query_param(query, "date").unwrap_or_default();
    let requested_date = requested_date.trim();
    let (y, m, d, date_str) = if requested_date.is_empty() {
        (today.year, today.month, today.day, today_str.clone())
    } else {
        match parse_iso_date(requested_date) {
            Some((y, m, d)) => (y, m, d, requested_date.to_owned()),
            None => {
                return v4_bad_request(
                    method,
                    "date must be a valid YYYY-MM-DD calendar date",
                    path,
                    request_id,
                );
            }
        }
    };

    match read_office_payroll(routes, owner_id, y, m, d, &date_str, &today_str).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, true),
    }
}

async fn read_office_payroll(
    routes: &NativeRoutes,
    owner_id: i64,
    y: i32,
    m: u32,
    d: u32,
    date_str: &str,
    today_str: &str,
) -> Result<Value, RouteStorageError> {
    let (ny, nm, nd) = shift_date_days(y, m, d, 1);
    let day_start_ms = local_midnight_ms(y, m, d);
    let day_end_ms = local_midnight_ms(ny, nm, nd);

    let list_payload = Map::from_iter([
        ("user_id".to_owned(), json!(owner_id)),
        ("updated_at_gte".to_owned(), json!(day_start_ms)),
        ("created_at_lt".to_owned(), json!(day_end_ms)),
        ("order_by".to_owned(), json!("updated_at_desc")),
        ("include_messages".to_owned(), json!(false)),
        (
            "settings_keys".to_owned(),
            json!([
                "canonicalProjectPath",
                "projectPath",
                "projectPaths",
                "coordinatorId",
                "_coordinatorSource",
                "parentConversationId",
                "folderId",
                "model",
                "preset"
            ]),
        ),
        ("limit".to_owned(), json!(MAX_CONVERSATIONS)),
    ]);

    let gate = routes.office_payroll_cache.owner_gate(owner_id);
    let mut cache = gate.lock().await;
    let need_hydrate = cache
        .by_date
        .get(date_str)
        .is_none_or(|state| !state.hydrated);

    let (pricing_data, bindings_res, list_res, persisted_res) = tokio::join!(
        pricing::load_pricing_data(routes),
        load_binding_directory(routes, owner_id),
        routes.query("conversation.list", list_payload),
        async {
            if need_hydrate {
                load_persisted_day_projection(routes, owner_id, date_str).await
            } else {
                None
            }
        },
    );
    let bindings = bindings_res?;
    let list_result = list_res?;
    let usd_to_cny = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(pricing::DEFAULT_USD_CNY_RATE);
    let pricing_hash = pricing::pricing_config_hash(&pricing_data);

    let rows = match &list_result {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(obj) => obj
            .get("conversations")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };

    // Keep at most today + currently inspected date in the per-owner cache so
    // switching dates never accumulates unbounded historical buckets.
    cache
        .by_date
        .retain(|key, _| key == today_str || key == date_str);
    let date_cache = cache.by_date.entry(date_str.to_owned()).or_default();

    // Hydrate in-memory date cache from durable record on cold in-memory date miss.
    if need_hydrate {
        date_cache.entries.clear();
        date_cache.pricing_hash = pricing_hash.clone();
        date_cache.day_start_ms = day_start_ms;
        date_cache.day_end_ms = day_end_ms;
        date_cache.had_persisted_record = false;
        date_cache.persisted_version = None;
        if let Some((ver, maybe_doc)) = persisted_res {
            date_cache.persisted_version = Some(ver);
            if let Some(doc) = maybe_doc {
                if doc.matches_scope(owner_id, date_str, day_start_ms, day_end_ms, &pricing_hash) {
                    date_cache.had_persisted_record = true;
                    for (conv_id, entry) in doc.entries {
                        let stamp = RevisionStamp {
                            rev: entry.r,
                            updated_at: entry.u,
                        };
                        date_cache
                            .entries
                            .insert(conv_id, (stamp, entry.t.unwrap_or_default()));
                    }
                }
            }
        }
        date_cache.hydrated = true;
    } else if date_cache.pricing_hash != pricing_hash
        || date_cache.day_start_ms != day_start_ms
        || date_cache.day_end_ms != day_end_ms
    {
        date_cache.entries.clear();
        date_cache.pricing_hash = pricing_hash.clone();
        date_cache.day_start_ms = day_start_ms;
        date_cache.day_end_ms = day_end_ms;
        date_cache.had_persisted_record = false;
    }

    let mut live_ids = HashSet::with_capacity(rows.len());
    let mut resolved: Vec<(ConvAttribution, ConvDayTotals)> = Vec::new();
    let mut misses: Vec<(
        ConvAttribution,
        Option<RevisionStamp>,
        String,
        Map<String, Value>,
    )> = Vec::new();
    let mut any_entry_changed = false;

    for row in rows {
        let Some(attr) = attribute_conversation(row, &bindings) else {
            continue;
        };
        live_ids.insert(attr.conv_id.clone());
        let stamp = extract_revision_stamp(row);

        if row_is_provably_empty(row) {
            if let Some(stamp) = stamp {
                let already_cached = date_cache
                    .entries
                    .get(&attr.conv_id)
                    .is_some_and(|(s, t)| *s == stamp && t.is_empty());
                if !already_cached {
                    date_cache
                        .entries
                        .insert(attr.conv_id.clone(), (stamp, ConvDayTotals::default()));
                    any_entry_changed = true;
                }
            }
            continue;
        }
        if let Some(stamp) = stamp {
            if let Some((cached_stamp, cached_totals)) = date_cache.entries.get(&attr.conv_id) {
                if *cached_stamp == stamp {
                    if !cached_totals.is_empty() {
                        resolved.push((attr, cached_totals.clone()));
                    }
                    continue;
                }
            }
        }

        let settings = row
            .get("metadata")
            .and_then(|m| m.get("settings"))
            .or_else(|| row.get("settings"))
            .and_then(Value::as_object);
        let fallback_model = settings
            .and_then(|s| non_empty_str(s, &["model", "preset"]))
            .unwrap_or("")
            .to_owned();
        let req = Map::from_iter([
            ("user_id".to_owned(), json!(owner_id)),
            ("conv_id".to_owned(), json!(attr.conv_id)),
            ("timestamp_gte".to_owned(), json!(day_start_ms)),
            ("timestamp_lt".to_owned(), json!(day_end_ms)),
            ("title_fallback_characters".to_owned(), json!(0)),
        ]);
        misses.push((attr, stamp, fallback_model, req));
    }

    let mut pruned_ids = HashSet::new();
    date_cache.entries.retain(|id, _| {
        if live_ids.contains(id) {
            true
        } else {
            pruned_ids.insert(id.clone());
            false
        }
    });
    let any_pruned = !pruned_ids.is_empty();

    let mut partial = false;
    if !misses.is_empty() {
        let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
        let chunk_results =
            futures_util::future::join_all(misses.chunks(TURN_USAGE_BATCH_SIZE).map(|chunk| {
                let payloads: Vec<Map<String, Value>> =
                    chunk.iter().map(|(_, _, _, req)| req.clone()).collect();
                routes.query_many("conversation.turn_usage", payloads)
            }))
            .await;
        for (chunk, chunk_res) in misses.chunks(TURN_USAGE_BATCH_SIZE).zip(chunk_results) {
            match chunk_res {
                Ok(projections) => {
                    for ((attr, stamp, fallback_model, _), projection) in
                        chunk.iter().zip(projections)
                    {
                        let proj_settings = projection
                            .pointer("/metadata/settings")
                            .and_then(Value::as_object);
                        let conv_model = proj_settings
                            .and_then(|s| non_empty_str(s, &["model", "preset"]))
                            .unwrap_or(fallback_model.as_str());
                        let turns = projection
                            .get("turns")
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let totals = compile_turns_day_cost(
                            turns,
                            conv_model,
                            &pricing_data,
                            usd_to_cny,
                            &plan_ids,
                        );
                        if let Some(stamp) = stamp {
                            date_cache
                                .entries
                                .insert(attr.conv_id.clone(), (*stamp, totals.clone()));
                            any_entry_changed = true;
                        }
                        if !totals.is_empty() {
                            resolved.push((
                                ConvAttribution {
                                    conv_id: attr.conv_id.clone(),
                                    title: attr.title.clone(),
                                    dept_key: attr.dept_key.clone(),
                                    dept_kind: attr.dept_kind,
                                    coordinator_id: attr.coordinator_id.clone(),
                                    is_lead: attr.is_lead,
                                },
                                totals,
                            ));
                        }
                    }
                }
                Err(err)
                    if err.code == "deadline_elapsed"
                        || err.code.contains("timeout")
                        || err.retryable =>
                {
                    partial = true;
                }
                Err(err) => return Err(err),
            }
        }
    }

    // Build exact-invalidation daily projection snapshot and flush asynchronously
    // off the GET read path after releasing the per-owner mutex so WAL sync never
    // stalls the HTTP response.
    let persist_job =
        if !partial && (any_entry_changed || any_pruned || !date_cache.had_persisted_record) {
            date_cache.persisted_version.map(|expected_ver| {
                let entries: BTreeMap<String, PersistedConvEntry> = date_cache
                    .entries
                    .iter()
                    .map(|(cid, (stamp, totals))| {
                        let t = (!totals.is_empty()).then(|| totals.clone());
                        (
                            cid.clone(),
                            PersistedConvEntry {
                                r: stamp.rev,
                                u: stamp.updated_at,
                                t,
                            },
                        )
                    })
                    .collect();
                let doc = PersistedDayProjection::new(
                    owner_id,
                    date_str.to_owned(),
                    day_start_ms,
                    day_end_ms,
                    pricing_hash,
                    entries,
                );
                (doc, expected_ver, pruned_ids)
            })
        } else {
            None
        };

    drop(cache);

    if let Some((doc, expected_ver, pruned_ids)) = persist_job {
        let store = routes.store_arc();
        let gate_bg = Arc::clone(&gate);
        let date_owned = doc.date.clone();
        let scope_pricing_hash = doc.pricing_hash.clone();
        let scope_day_start_ms = doc.day_start_ms;
        let scope_day_end_ms = doc.day_end_ms;
        let handle = crate::spawn_task(async move {
            if let Some(update) =
                persist_day_projection_via_store(&store, doc, expected_ver, &pruned_ids).await
            {
                let mut state = gate_bg.lock().await;
                if let Some(day_state) = state.by_date.get_mut(&date_owned) {
                    let same_scope = day_state.pricing_hash == scope_pricing_hash
                        && day_state.day_start_ms == scope_day_start_ms
                        && day_state.day_end_ms == scope_day_end_ms;
                    if day_state
                        .persisted_version
                        .is_none_or(|cur| update.version >= cur)
                    {
                        day_state.persisted_version = Some(update.version);
                        if same_scope {
                            day_state.had_persisted_record = update.saved;
                        }
                    }
                }
            }
        });
        routes.office_payroll_cache.track_persist(handle);
    }

    let mut company = ConvDayTotals::default();
    let mut active_conversations: i64 = 0;
    let mut departments_map: HashMap<String, DeptAccum> = HashMap::new();

    for (attr, totals) in resolved {
        active_conversations = active_conversations.saturating_add(1);
        company.cost_cny += totals.cost_cny;
        company.cost_usd += totals.cost_usd;
        company.cache_savings_cny += totals.cache_savings_cny;
        company.cache_savings_usd += totals.cache_savings_usd;
        company.input_tokens = company.input_tokens.saturating_add(totals.input_tokens);
        company.output_tokens = company.output_tokens.saturating_add(totals.output_tokens);
        company.cache_read_tokens = company
            .cache_read_tokens
            .saturating_add(totals.cache_read_tokens);
        company.cache_write_tokens = company
            .cache_write_tokens
            .saturating_add(totals.cache_write_tokens);
        company.thinking_tokens = company
            .thinking_tokens
            .saturating_add(totals.thinking_tokens);
        company.turns = company.turns.saturating_add(totals.turns);
        company.api_rounds = company.api_rounds.saturating_add(totals.api_rounds);
        company.subscription_cost_cny += totals.subscription_cost_cny;
        company.subscription_cost_usd += totals.subscription_cost_usd;
        company.api_cash_cost_cny += totals.api_cash_cost_cny;
        company.api_cash_cost_usd += totals.api_cash_cost_usd;
        company.subscription_rounds = company
            .subscription_rounds
            .saturating_add(totals.subscription_rounds);
        company.api_cash_rounds = company
            .api_cash_rounds
            .saturating_add(totals.api_cash_rounds);

        let dept = departments_map
            .entry(attr.dept_key.clone())
            .or_insert_with(|| DeptAccum {
                key: attr.dept_key.clone(),
                kind: attr.dept_kind,
                coordinator_id: attr.coordinator_id.clone(),
                totals: ConvDayTotals::default(),
                staff: Vec::new(),
            });
        dept.totals.cost_cny += totals.cost_cny;
        dept.totals.cost_usd += totals.cost_usd;
        dept.totals.cache_savings_cny += totals.cache_savings_cny;
        dept.totals.cache_savings_usd += totals.cache_savings_usd;
        dept.totals.input_tokens = dept.totals.input_tokens.saturating_add(totals.input_tokens);
        dept.totals.output_tokens = dept
            .totals
            .output_tokens
            .saturating_add(totals.output_tokens);
        dept.totals.cache_read_tokens = dept
            .totals
            .cache_read_tokens
            .saturating_add(totals.cache_read_tokens);
        dept.totals.cache_write_tokens = dept
            .totals
            .cache_write_tokens
            .saturating_add(totals.cache_write_tokens);
        dept.totals.thinking_tokens = dept
            .totals
            .thinking_tokens
            .saturating_add(totals.thinking_tokens);
        dept.totals.turns = dept.totals.turns.saturating_add(totals.turns);
        dept.totals.api_rounds = dept.totals.api_rounds.saturating_add(totals.api_rounds);
        dept.totals.subscription_cost_cny += totals.subscription_cost_cny;
        dept.totals.subscription_cost_usd += totals.subscription_cost_usd;
        dept.totals.api_cash_cost_cny += totals.api_cash_cost_cny;
        dept.totals.api_cash_cost_usd += totals.api_cash_cost_usd;
        dept.totals.subscription_rounds = dept
            .totals
            .subscription_rounds
            .saturating_add(totals.subscription_rounds);
        dept.totals.api_cash_rounds = dept
            .totals
            .api_cash_rounds
            .saturating_add(totals.api_cash_rounds);
        for (model, m_totals) in &totals.models {
            let entry = dept.totals.models.entry(model.clone()).or_default();
            entry.cost_cny += m_totals.cost_cny;
            entry.cost_usd += m_totals.cost_usd;
            entry.tokens = entry.tokens.saturating_add(m_totals.tokens);
            entry.rounds = entry.rounds.saturating_add(m_totals.rounds);
        }

        dept.staff.push(json!({
            "conversationId": attr.conv_id,
            "title": attr.title,
            "isLead": attr.is_lead,
            "costCny": round4(totals.cost_cny),
            "costUsd": round4(totals.cost_usd),
            "subscriptionCostCny": round4(totals.subscription_cost_cny),
            "subscriptionCostUsd": round4(totals.subscription_cost_usd),
            "apiCashCostCny": round4(totals.api_cash_cost_cny),
            "apiCashCostUsd": round4(totals.api_cash_cost_usd),
            "subscriptionRounds": totals.subscription_rounds,
            "apiCashRounds": totals.api_cash_rounds,
            "cacheSavingsCny": round4(totals.cache_savings_cny),
            "inputTokens": totals.input_tokens,
            "outputTokens": totals.output_tokens,
            "cacheReadTokens": totals.cache_read_tokens,
            "cacheWriteTokens": totals.cache_write_tokens,
            "thinkingTokens": totals.thinking_tokens,
            "totalTokens": totals.total_tokens(),
            "turns": totals.turns,
            "apiRounds": totals.api_rounds,
            "primaryModel": totals.primary_model(),
        }));
    }

    let mut departments_list: Vec<DeptAccum> = departments_map.into_values().collect();
    departments_list.sort_by(|a, b| {
        b.totals
            .cost_cny
            .total_cmp(&a.totals.cost_cny)
            .then_with(|| b.totals.total_tokens().cmp(&a.totals.total_tokens()))
            .then_with(|| a.key.cmp(&b.key))
    });

    let departments_json: Vec<Value> = departments_list
        .into_iter()
        .map(|mut dept| {
            dept.staff.sort_by(|a, b| {
                json_f64(b.get("costCny"))
                    .total_cmp(&json_f64(a.get("costCny")))
                    .then_with(|| {
                        json_i64(b.get("totalTokens")).cmp(&json_i64(a.get("totalTokens")))
                    })
                    .then_with(|| {
                        a.get("conversationId")
                            .and_then(Value::as_str)
                            .cmp(&b.get("conversationId").and_then(Value::as_str))
                    })
            });
            let total_tokens = dept.totals.total_tokens();
            let hit_rate = cache_hit_rate(
                dept.totals.input_tokens,
                dept.totals.cache_read_tokens,
                dept.totals.cache_write_tokens,
            );
            let mut models_vec: Vec<(String, ModelTotals)> =
                dept.totals.models.into_iter().collect();
            models_vec.sort_by(|(ma, a), (mb, b)| {
                b.cost_cny
                    .total_cmp(&a.cost_cny)
                    .then_with(|| b.tokens.cmp(&a.tokens))
                    .then_with(|| ma.cmp(mb))
            });
            let primary_model = models_vec
                .first()
                .map(|(m, _)| m.clone())
                .unwrap_or_default();
            let models_json: Vec<Value> = models_vec
                .into_iter()
                .map(|(model, mt)| {
                    json!({
                        "model": model,
                        "costCny": round4(mt.cost_cny),
                        "costUsd": round4(mt.cost_usd),
                        "tokens": mt.tokens,
                        "rounds": mt.rounds,
                    })
                })
                .collect();
            json!({
                "key": dept.key,
                "kind": dept.kind,
                "coordinatorId": dept.coordinator_id,
                "costCny": round4(dept.totals.cost_cny),
                "costUsd": round4(dept.totals.cost_usd),
                "subscriptionCostCny": round4(dept.totals.subscription_cost_cny),
                "subscriptionCostUsd": round4(dept.totals.subscription_cost_usd),
                "apiCashCostCny": round4(dept.totals.api_cash_cost_cny),
                "apiCashCostUsd": round4(dept.totals.api_cash_cost_usd),
                "subscriptionRounds": dept.totals.subscription_rounds,
                "apiCashRounds": dept.totals.api_cash_rounds,
                "cacheSavingsCny": round4(dept.totals.cache_savings_cny),
                "cacheSavingsUsd": round4(dept.totals.cache_savings_usd),
                "inputTokens": dept.totals.input_tokens,
                "outputTokens": dept.totals.output_tokens,
                "cacheReadTokens": dept.totals.cache_read_tokens,
                "cacheWriteTokens": dept.totals.cache_write_tokens,
                "thinkingTokens": dept.totals.thinking_tokens,
                "totalTokens": total_tokens,
                "cacheHitRate": hit_rate,
                "turns": dept.totals.turns,
                "apiRounds": dept.totals.api_rounds,
                "staffCount": dept.staff.len(),
                "primaryModel": primary_model,
                "models": models_json,
                "staff": dept.staff,
            })
        })
        .collect();

    Ok(json!({
        "contract": PAYROLL_CONTRACT,
        "date": date_str,
        "usdToCny": usd_to_cny,
        "partial": partial,
        "company": {
            "costCny": round4(company.cost_cny),
            "costUsd": round4(company.cost_usd),
            "subscriptionCostCny": round4(company.subscription_cost_cny),
            "subscriptionCostUsd": round4(company.subscription_cost_usd),
            "apiCashCostCny": round4(company.api_cash_cost_cny),
            "apiCashCostUsd": round4(company.api_cash_cost_usd),
            "subscriptionRounds": company.subscription_rounds,
            "apiCashRounds": company.api_cash_rounds,
            "cacheSavingsCny": round4(company.cache_savings_cny),
            "cacheSavingsUsd": round4(company.cache_savings_usd),
            "inputTokens": company.input_tokens,
            "outputTokens": company.output_tokens,
            "cacheReadTokens": company.cache_read_tokens,
            "cacheWriteTokens": company.cache_write_tokens,
            "thinkingTokens": company.thinking_tokens,
            "totalTokens": company.total_tokens(),
            "cacheHitRate": cache_hit_rate(
                company.input_tokens,
                company.cache_read_tokens,
                company.cache_write_tokens,
            ),
            "turns": company.turns,
            "apiRounds": company.api_rounds,
            "activeConversations": active_conversations,
        },
        "departments": departments_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_pricing() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("inputPrice".to_owned(), json!(10.0));
        m.insert("outputPrice".to_owned(), json!(30.0));
        m.insert("cacheWriteMul".to_owned(), json!(1.25));
        m.insert("cacheReadMul".to_owned(), json!(0.1));
        m.insert("usdToCny".to_owned(), json!(7.0));
        m
    }

    #[test]
    fn parse_iso_date_validates_calendar_dates() {
        assert_eq!(parse_iso_date("2026-12-13"), Some((2026, 12, 13)));
        assert_eq!(parse_iso_date("2024-02-29"), Some((2024, 2, 29)));
        assert_eq!(parse_iso_date("2026-02-29"), None);
        assert_eq!(parse_iso_date("2026-13-01"), None);
        assert_eq!(parse_iso_date("not-a-date"), None);
    }

    #[test]
    fn compile_turns_day_cost_prices_api_rounds_without_double_counting_turn_usage() {
        let pricing = default_pricing();
        let turns = vec![
            json!({
                "model": "claude-sonnet-4-5",
                "usage": { "input_tokens": 999_999, "output_tokens": 999_999 },
                "apiRounds": [
                    {
                        "model": "claude-sonnet-4-5",
                        "usage": {
                            "input_tokens": 1_000,
                            "output_tokens": 500,
                            "cache_read_input_tokens": 9_000
                        }
                    },
                    {
                        "model": "claude-sonnet-4-5",
                        "usage": {
                            "input_tokens": 2_000,
                            "output_tokens": 1_000
                        }
                    }
                ]
            }),
            json!({
                "model": "unknown-custom-model",
                "usage": {
                    "prompt_tokens": 1_000_000,
                    "completion_tokens": 0
                }
            }),
        ];
        let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
        let totals = compile_turns_day_cost(&turns, "", &pricing, 7.0, &plan_ids);
        assert_eq!(totals.turns, 2);
        assert_eq!(totals.api_rounds, 3);
        assert_eq!(totals.input_tokens, 1_003_000);
        assert_eq!(totals.output_tokens, 1_500);
        assert_eq!(totals.cache_read_tokens, 9_000);
        assert!(
            totals.cost_cny > 70.0,
            "expected custom fallback + sonnet cost > 70 CNY"
        );
        assert!(
            totals.cache_savings_cny > 0.0,
            "expected positive cache savings"
        );
    }

    #[test]
    fn compile_turns_day_cost_uses_conversation_fallback_model_for_camel_case_turns() {
        let pricing = default_pricing();
        let turns = vec![json!({
            "usage": {
                "inputTokens": 1_000_000,
                "outputTokens": 0,
                "cacheReadTokens": 0
            }
        })];
        let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
        let totals = compile_turns_day_cost(&turns, "deepseek-v3.2", &pricing, 7.0, &plan_ids);
        assert_eq!(totals.turns, 1);
        assert_eq!(totals.api_rounds, 1);
        assert_eq!(totals.input_tokens, 1_000_000);
        // DeepSeek v3.2 input is ~$0.28/M (~2.0 CNY at 7.0), far below legacy $10/M (70 CNY).
        assert!(
            totals.cost_cny > 0.5 && totals.cost_cny < 5.0,
            "expected deepseek fallback pricing, got {} CNY",
            totals.cost_cny
        );
    }

    #[test]
    fn attribute_conversation_separates_router_watchdog_projects_and_personal() {
        let mut by_project = HashMap::new();
        let mut by_coordinator = HashMap::new();
        by_project.insert("/repo/tofu".to_owned(), "lead-tofu".to_owned());
        by_coordinator.insert("lead-tofu".to_owned(), "/repo/tofu".to_owned());
        let bindings = BindingDirectory {
            router_path: "/router".to_owned(),
            router_conv: "conv-router".to_owned(),
            watchdog_path: "/watchdog".to_owned(),
            watchdog_conv: "conv-watchdog".to_owned(),
            by_project,
            by_coordinator,
        };

        let lead = attribute_conversation(
            &json!({"id": "lead-tofu", "title": "Lead", "settings": {"projectPath": "/repo/tofu"}}),
            &bindings,
        )
        .unwrap();
        assert_eq!(lead.dept_kind, "project");
        assert_eq!(lead.dept_key, "/repo/tofu");
        assert!(lead.is_lead);

        let worker = attribute_conversation(
            &json!({"id": "w-1", "title": "Fix", "settings": {"coordinatorId": "lead-tofu"}}),
            &bindings,
        )
        .unwrap();
        assert_eq!(worker.dept_kind, "project");
        assert_eq!(worker.dept_key, "/repo/tofu");
        assert!(!worker.is_lead);

        let personal = attribute_conversation(
            &json!({"id": "chat-1", "title": "Quick Q", "settings": {}}),
            &bindings,
        )
        .unwrap();
        assert_eq!(personal.dept_kind, "personal");
        assert_eq!(personal.dept_key, PERSONAL_DEPARTMENT_KEY);
        assert!(personal.coordinator_id.is_none());
    }

    #[ignore]
    #[tokio::test]
    async fn bench_p2_office_payroll_500_convs() {
        use crate::routes::ApiStoragePort;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        struct BenchPayrollStore {
            records: Mutex<HashMap<(String, String), (i64, Value)>>,
            turn_usage_items: AtomicUsize,
            rpc_round_trips: AtomicUsize,
            bumped_rev: Mutex<u64>,
            convs: Vec<Value>,
        }

        impl BenchPayrollStore {
            fn new() -> Arc<Self> {
                let mut convs = Vec::with_capacity(500);
                let base_ts = local_midnight_ms(2026, 12, 13) + 3_600_000;
                for i in 0..500usize {
                    // 150 empty (msg_count == 0), 150 rev == 0, 200 rev >= 1
                    let (msg_count, rev) = if i < 150 {
                        (0u64, 1u64)
                    } else if i < 300 {
                        (4u64, 0u64)
                    } else {
                        (6u64, 5u64)
                    };
                    let settings = if i % 4 == 0 {
                        json!({"projectPath": "/workspace/tofu"})
                    } else if i % 4 == 1 {
                        json!({"coordinatorId": "lead-tofu", "projectPath": "/workspace/tofu"})
                    } else {
                        json!({})
                    };
                    convs.push(json!({
                        "id": format!("conv-{i:04}"),
                        "title": format!("Task {i}"),
                        "rev": rev,
                        "updated_at": base_ts + (i as i64) * 1000,
                        "msg_count": msg_count,
                        "settings": settings,
                    }));
                }
                Arc::new(Self {
                    records: Mutex::new(HashMap::new()),
                    turn_usage_items: AtomicUsize::new(0),
                    rpc_round_trips: AtomicUsize::new(0),
                    bumped_rev: Mutex::new(5),
                    convs,
                })
            }

            fn reset_counts(&self) {
                self.turn_usage_items.store(0, Ordering::SeqCst);
                self.rpc_round_trips.store(0, Ordering::SeqCst);
            }
        }

        impl ApiStoragePort for BenchPayrollStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                match operation {
                    "record.get" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        let guard = self.records.lock().unwrap();
                        if let Some((ver, val)) = guard.get(&(ns.to_owned(), key.to_owned())) {
                            Ok(json!({ "key": key, "version": ver, "value": val }))
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    "record.list" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if ns == "project.coordination.binding.v1" {
                            return Ok(json!([{
                                "key": "1:proj-tofu",
                                "version": 1,
                                "value": {
                                    "user_id": 1,
                                    "projectPath": "/workspace/tofu",
                                    "conversationId": "lead-tofu"
                                }
                            }]));
                        }
                        let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                        let guard = self.records.lock().unwrap();
                        let rows: Vec<Value> = guard
                            .iter()
                            .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
                            .map(|((_, k), (ver, val))| json!({"key": k, "version": ver, "value": val}))
                            .collect();
                        Ok(Value::Array(rows))
                    }
                    "conversation.list" => {
                        let bumped = *self.bumped_rev.lock().unwrap();
                        let mut items = self.convs.clone();
                        if bumped != 5 {
                            if let Some(obj) = items[350].as_object_mut() {
                                obj.insert("rev".to_owned(), json!(bumped));
                                obj.insert(
                                    "updated_at".to_owned(),
                                    json!(
                                        local_midnight_ms(2026, 12, 13) + 9_000_000 + bumped as i64
                                    ),
                                );
                            }
                        }
                        Ok(json!({ "items": items }))
                    }
                    "conversation.turn_usage" => {
                        self.turn_usage_items.fetch_add(1, Ordering::SeqCst);
                        let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                        let idx: usize = cid
                            .strip_prefix("conv-")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        if idx < 150 {
                            return Ok(json!({ "turns": [] }));
                        }
                        let model = match idx % 4 {
                            0 => "claude-sonnet-4-5",
                            1 => "gpt-5.5",
                            2 => "qwen3.5-plus",
                            _ => "deepseek-v4-flash",
                        };
                        let turns: Vec<Value> = (0..3)
                            .map(|_| {
                                json!({
                                    "model": model,
                                    "apiRounds": [
                                        {
                                            "model": model,
                                            "usage": {
                                                "input_tokens": 12_000,
                                                "output_tokens": 2_000,
                                                "cache_read_input_tokens": 80_000,
                                                "cache_creation_input_tokens": 4_000
                                            }
                                        },
                                        {
                                            "model": model,
                                            "usage": {
                                                "input_tokens": 18_000,
                                                "output_tokens": 3_500,
                                                "cache_read_input_tokens": 90_000
                                            }
                                        }
                                    ]
                                })
                            })
                            .collect();
                        Ok(json!({ "turns": turns }))
                    }
                    _ => Ok(Value::Null),
                }
            }

            fn query_many(
                &self,
                operation: &str,
                payloads: Vec<Map<String, Value>>,
            ) -> Result<Vec<Value>, RouteStorageError> {
                self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                let mut out = Vec::with_capacity(payloads.len());
                for p in &payloads {
                    // Do not double-count rpc_round_trips inside batch
                    let before = self.rpc_round_trips.load(Ordering::SeqCst);
                    out.push(self.query(operation, p)?);
                    self.rpc_round_trips.store(before, Ordering::SeqCst);
                }
                Ok(out)
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                if operation == "record.put" {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let expected = payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let mut guard = self.records.lock().unwrap();
                    let cur = guard
                        .get(&(ns.clone(), key.clone()))
                        .map(|(v, _)| *v)
                        .unwrap_or(0);
                    if expected != cur {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version conflict",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next = cur + 1;
                    guard.insert((ns, key), (next, val));
                    return Ok(json!({ "version": next }));
                }
                Ok(Value::Null)
            }
        }

        let store = BenchPayrollStore::new();
        let routes_1 = NativeRoutes::with_store(store.clone());

        // Phase 1: Cold fresh store
        store.reset_counts();
        let t0 = Instant::now();
        let res1 = read_office_payroll(&routes_1, 1, 2026, 12, 13, "2026-12-13", "2026-12-13")
            .await
            .unwrap();
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cold_tu = store.turn_usage_items.load(Ordering::SeqCst);
        let cold_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
        assert_eq!(res1["company"]["activeConversations"], 350);
        routes_1.flush_office_payroll_persistence().await;

        // Phase 2: Cold AFTER RESTART (new NativeRoutes with empty in-memory cache, same durable store)
        let routes_2 = NativeRoutes::with_store(store.clone());
        store.reset_counts();
        let t1 = Instant::now();
        let res2 = read_office_payroll(&routes_2, 1, 2026, 12, 13, "2026-12-13", "2026-12-13")
            .await
            .unwrap();
        let restart_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let restart_tu = store.turn_usage_items.load(Ordering::SeqCst);
        let restart_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
        assert_eq!(res2["company"]["activeConversations"], 350);

        // Phase 3: Single conversation changed (bump conv-0350 rev) on routes_2
        *store.bumped_rev.lock().unwrap() = 6;
        store.reset_counts();
        let t2 = Instant::now();
        let res3 = read_office_payroll(&routes_2, 1, 2026, 12, 13, "2026-12-13", "2026-12-13")
            .await
            .unwrap();
        let single_ms = t2.elapsed().as_secs_f64() * 1000.0;
        let single_tu = store.turn_usage_items.load(Ordering::SeqCst);
        let single_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
        assert_eq!(res3["company"]["activeConversations"], 350);

        println!(
            "BENCH_P2_PAYROLL cold_fresh: turn_usage={} rpcs={} wall_ms={:.3} | cold_after_restart: turn_usage={} rpcs={} wall_ms={:.3} | single_conv_change: turn_usage={} rpcs={} wall_ms={:.3}",
            cold_tu, cold_rpcs, cold_ms, restart_tu, restart_rpcs, restart_ms, single_tu, single_rpcs, single_ms
        );
    }

    #[test]
    fn attribute_conversation_rolls_worktree_workers_and_children_into_owning_project() {
        let mut bindings = BindingDirectory {
            router_path: "/data/router/1".to_owned(),
            router_conv: "coordinator-router".to_owned(),
            watchdog_path: "/data/router/1/.tofu-watchdog".to_owned(),
            watchdog_conv: "coordinator-watchdog".to_owned(),
            by_project: HashMap::new(),
            by_coordinator: HashMap::new(),
        };
        bindings
            .by_project
            .insert("/repo/tofu".to_owned(), "coordinator-tofu".to_owned());
        bindings
            .by_coordinator
            .insert("coordinator-tofu".to_owned(), "/repo/tofu".to_owned());

        // Worktree worker with `projectPath` inside `data/worktrees/asgn-1` and `canonicalProjectPath` = `/repo/tofu`.
        let worktree_worker = json!({
            "id": "worker-wt-1",
            "settings": {
                "projectPath": "/repo/tofu/data/worktrees/asgn-1",
                "canonicalProjectPath": "/repo/tofu",
                "_coordinatorSource": "coordinator-tofu",
            }
        });
        let attr = attribute_conversation(&worktree_worker, &bindings)
            .expect("worktree worker attributed");
        assert_eq!(attr.dept_key, "/repo/tofu");
        assert_eq!(attr.dept_kind, "project");
        assert_eq!(attr.coordinator_id.as_deref(), Some("coordinator-tofu"));
        assert!(!attr.is_lead);

        // Child conversation created via `conversation_create` with `parentConversationId` = Lead ID and no `canonicalProjectPath`.
        let child_conv = json!({
            "id": "conv-child-1",
            "settings": {
                "projectPath": "/repo/tofu/data/worktrees/asgn-2",
                "parentConversationId": "coordinator-tofu",
            }
        });
        let child_attr =
            attribute_conversation(&child_conv, &bindings).expect("child conv attributed");
        assert_eq!(child_attr.dept_key, "/repo/tofu");
        assert_eq!(child_attr.dept_kind, "project");
        assert_eq!(
            child_attr.coordinator_id.as_deref(),
            Some("coordinator-tofu")
        );
        assert!(!child_attr.is_lead);
    }

    #[test]
    fn compile_turns_day_cost_separates_subscription_equivalent_from_api_cash_spend() {
        let pricing_data = default_pricing();
        let turns = vec![json!({
            "model": "gpt-6.2-sol",
            "apiRounds": [
                {
                    "model": "gpt-6.2-sol",
                    "providerId": "oauth_codex",
                    "subscriptionProvider": "codex",
                    "accountId": "oa_acct_1",
                    "usage": {
                        "prompt_tokens": 10_000,
                        "completion_tokens": 1_000,
                        "cache_read_tokens": 6_000
                    }
                },
                {
                    "model": "claude-sonnet-4-6",
                    "providerId": "anthropic",
                    "usage": {
                        "prompt_tokens": 5_000,
                        "completion_tokens": 500
                    }
                }
            ]
        })];
        let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
        let totals = compile_turns_day_cost(&turns, "", &pricing_data, 7.25, &plan_ids);
        assert_eq!(totals.api_rounds, 2);
        assert_eq!(totals.subscription_rounds, 1);
        assert_eq!(totals.api_cash_rounds, 1);
        assert!(totals.subscription_cost_cny > 0.0);
        assert!(totals.api_cash_cost_cny > 0.0);
        assert!(
            ((totals.subscription_cost_cny + totals.api_cash_cost_cny) - totals.cost_cny).abs()
                < 1e-6,
            "subscription + cash must sum exactly to total equivalent cost"
        );
    }

    #[tokio::test]
    async fn office_payroll_recovers_from_cas_conflict_and_skips_stampless_only_write() {
        use crate::routes::ApiStoragePort;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ConflictPayrollStore {
            records: Mutex<HashMap<(String, String), (i64, Value)>>,
            convs: Mutex<Vec<Value>>,
            put_calls: AtomicUsize,
            pricing_data: Map<String, Value>,
        }

        impl ApiStoragePort for ConflictPayrollStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "record.get" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        let guard = self.records.lock().unwrap();
                        if let Some((ver, val)) = guard.get(&(ns.to_owned(), key.to_owned())) {
                            Ok(json!({ "key": key, "version": ver, "value": val }))
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    "record.list" => Ok(Value::Array(Vec::new())),
                    "conversation.list" => {
                        Ok(json!({ "items": self.convs.lock().unwrap().clone() }))
                    }
                    "conversation.turn_usage" => {
                        let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                        let tokens = match cid {
                            "conv-a" => 1_000,
                            "conv-b" => 2_000,
                            _ => 500,
                        };
                        Ok(json!({
                            "turns": [{
                                "model": "claude-sonnet-4-5",
                                "usage": { "input_tokens": tokens, "output_tokens": 100 }
                            }]
                        }))
                    }
                    "config.get" | "pricing.get" => Ok(Value::Object(self.pricing_data.clone())),
                    _ => Ok(Value::Null),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.put" {
                    self.put_calls.fetch_add(1, Ordering::SeqCst);
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let expected = payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let mut guard = self.records.lock().unwrap();
                    let cur = guard
                        .get(&(ns.clone(), key.clone()))
                        .map(|(v, _)| *v)
                        .unwrap_or(0);
                    if expected != cur {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version conflict",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next = cur + 1;
                    guard.insert((ns, key), (next, val));
                    return Ok(json!({ "version": next }));
                }
                Ok(Value::Null)
            }
        }

        let owner = 901;
        let date_str = "2026-12-13";
        let day_start_ms = local_midnight_ms(2026, 12, 13);
        let day_end_ms = local_midnight_ms(2026, 12, 14);
        let rec_key = (
            PAYROLL_DAY_PROJECTION_NAMESPACE.to_owned(),
            day_projection_key(owner, date_str),
        );
        let store = Arc::new(ConflictPayrollStore {
            records: Mutex::new(HashMap::new()),
            convs: Mutex::new(vec![
                json!({"id": "conv-a", "rev": 1, "updated_at": day_start_ms + 100, "msg_count": 2}),
                json!({"id": "conv-b", "rev": 1, "updated_at": day_start_ms + 100, "msg_count": 2}),
            ]),
            put_calls: AtomicUsize::new(0),
            pricing_data: default_pricing(),
        });
        let routes = NativeRoutes::with_store(store.clone());

        // 1. Initial cold read persists version 1.
        read_office_payroll(&routes, owner, 2026, 12, 13, date_str, date_str)
            .await
            .unwrap();
        routes.flush_office_payroll_persistence().await;
        let (v1, v1_val) = store
            .records
            .lock()
            .unwrap()
            .get(&rec_key)
            .cloned()
            .unwrap();
        assert_eq!(v1, 1);
        let v1_doc: PersistedDayProjection = serde_json::from_value(v1_val).unwrap();
        let pricing_hash = v1_doc.pricing_hash.clone();

        // 2. Simulate concurrent writer advancing storage to version 2 with matching schema,
        //    newer `conv-a` `(5, 500)`, older `conv-b` `(1, 100)`, and extra `conv-remote` `(3, 300)`.
        let mut remote_entries = BTreeMap::new();
        remote_entries.insert(
            "conv-a".to_owned(),
            PersistedConvEntry {
                r: 5,
                u: day_start_ms + 500,
                t: Some(ConvDayTotals {
                    input_tokens: 9_999,
                    turns: 1,
                    api_rounds: 1,
                    ..ConvDayTotals::default()
                }),
            },
        );
        remote_entries.insert(
            "conv-b".to_owned(),
            PersistedConvEntry {
                r: 1,
                u: day_start_ms + 100,
                t: Some(ConvDayTotals::default()),
            },
        );
        remote_entries.insert(
            "conv-remote".to_owned(),
            PersistedConvEntry {
                r: 3,
                u: day_start_ms + 300,
                t: Some(ConvDayTotals {
                    input_tokens: 7_777,
                    turns: 1,
                    api_rounds: 1,
                    ..ConvDayTotals::default()
                }),
            },
        );
        let remote_doc = PersistedDayProjection {
            v: PROJECTION_SCHEMA_VERSION,
            owner_id: owner,
            date: date_str.to_owned(),
            day_start_ms,
            day_end_ms,
            pricing_hash: pricing_hash.clone(),
            entries: remote_entries,
        };
        store.records.lock().unwrap().insert(
            rec_key.clone(),
            (2, serde_json::to_value(&remote_doc).unwrap()),
        );

        // Local reader sees `conv-b` bump to `(4, 400)` while `conv-a` is still `(1, 100)`.
        *store.convs.lock().unwrap() = vec![
            json!({"id": "conv-a", "rev": 1, "updated_at": day_start_ms + 100, "msg_count": 2}),
            json!({"id": "conv-b", "rev": 4, "updated_at": day_start_ms + 400, "msg_count": 4}),
        ];
        read_office_payroll(&routes, owner, 2026, 12, 13, date_str, date_str)
            .await
            .unwrap();
        routes.flush_office_payroll_persistence().await;

        let (v3, v3_val) = store
            .records
            .lock()
            .unwrap()
            .get(&rec_key)
            .cloned()
            .unwrap();
        assert_eq!(
            v3, 3,
            "CAS conflict must reload, merge, and advance to version 3"
        );
        let v3_doc: PersistedDayProjection = serde_json::from_value(v3_val).unwrap();
        assert_eq!(v3_doc.entries["conv-a"].r, 5);
        assert_eq!(v3_doc.entries["conv-b"].r, 4);
        assert_eq!(v3_doc.entries["conv-remote"].r, 3);

        // 3. Subsequent change succeeds on version 4 without a stale-version conflict.
        let puts_before_v4 = store.put_calls.load(Ordering::SeqCst);
        *store.convs.lock().unwrap() = vec![
            json!({"id": "conv-a", "rev": 1, "updated_at": day_start_ms + 100, "msg_count": 2}),
            json!({"id": "conv-b", "rev": 6, "updated_at": day_start_ms + 600, "msg_count": 5}),
        ];
        read_office_payroll(&routes, owner, 2026, 12, 13, date_str, date_str)
            .await
            .unwrap();
        routes.flush_office_payroll_persistence().await;
        assert_eq!(store.records.lock().unwrap().get(&rec_key).unwrap().0, 4);
        assert_eq!(store.put_calls.load(Ordering::SeqCst), puts_before_v4 + 1);

        // 4. Conflict against mismatched legacy schema (`v: 1`) advances version without merging it.
        let mut legacy_entries = BTreeMap::new();
        legacy_entries.insert(
            "conv-legacy".to_owned(),
            PersistedConvEntry {
                r: 99,
                u: day_start_ms + 999,
                t: None,
            },
        );
        let legacy_doc = PersistedDayProjection {
            v: 1,
            owner_id: owner,
            date: date_str.to_owned(),
            day_start_ms,
            day_end_ms,
            pricing_hash,
            entries: legacy_entries,
        };
        store.records.lock().unwrap().insert(
            rec_key.clone(),
            (5, serde_json::to_value(&legacy_doc).unwrap()),
        );
        *store.convs.lock().unwrap() = vec![
            json!({"id": "conv-a", "rev": 1, "updated_at": day_start_ms + 100, "msg_count": 2}),
            json!({"id": "conv-b", "rev": 7, "updated_at": day_start_ms + 700, "msg_count": 6}),
        ];
        read_office_payroll(&routes, owner, 2026, 12, 13, date_str, date_str)
            .await
            .unwrap();
        routes.flush_office_payroll_persistence().await;
        let (v6, v6_val) = store
            .records
            .lock()
            .unwrap()
            .get(&rec_key)
            .cloned()
            .unwrap();
        assert_eq!(v6, 6);
        let v6_doc: PersistedDayProjection = serde_json::from_value(v6_val).unwrap();
        assert!(!v6_doc.entries.contains_key("conv-legacy"));
        assert_eq!(v6_doc.entries["conv-b"].r, 7);

        // 5. Stampless-only miss must NOT trigger a redundant `record.put`.
        let puts_before_stampless = store.put_calls.load(Ordering::SeqCst);
        *store.convs.lock().unwrap() = vec![
            json!({"id": "conv-a", "rev": 1, "updated_at": day_start_ms + 100, "msg_count": 2}),
            json!({"id": "conv-b", "rev": 7, "updated_at": day_start_ms + 700, "msg_count": 6}),
            json!({"id": "conv-stampless", "msg_count": 2}),
        ];
        read_office_payroll(&routes, owner, 2026, 12, 13, date_str, date_str)
            .await
            .unwrap();
        routes.flush_office_payroll_persistence().await;
        assert_eq!(
            store.put_calls.load(Ordering::SeqCst),
            puts_before_stampless,
            "stampless miss writes nothing to cache and must not trigger record.put"
        );
    }
}
