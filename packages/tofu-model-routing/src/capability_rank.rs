//! Unified zero-hyperparameter model capability, lineage-supersession, and
//! Pareto-dominance ranking authority shared across all automatic model
//! selectors (`compile_cost_optimal_fallbacks`, `compile_fallbacks`,
//! `capability_routes_for_authority`, `plan_next_dispatch`, compaction,
//! review panels, figure visual audit/workshop, translation, and CLI workers).
//!
//! # Standing design invariants
//! - **Single authority**: every automatic selector computes effective
//!   capability signals, same-lineage version supersession, and objective
//!   quality-vs-price Pareto dominance through this module instead of
//!   re-implementing divergent ad-hoc tuples.
//! - **Zero tuning hyperparameters**: no magic age cutoffs, score floors,
//!   price multipliers, or top-k truncations. Dominance and supersession derive
//!   strictly from factual observations: Artificial Analysis Intelligence
//!   Index (`aa_index/models.json`), official/upstream release dates, factual
//!   pricing, channel tiers, context windows, and structural model-lineage
//!   version ordering.
//! - **Truthful scale separation**: AA Intelligence scores (`0..100`) are
//!   never compared on the same raw numeric axis as uncalibrated catalog
//!   placeholder `quality_rank` values (`50.0` / `90.0` / `0.5`). When AA
//!   intelligence evidence is loaded for a candidate pool, AA-benchmarked
//!   models rank by their objective benchmark scores without letting unscored
//!   legacy models masquerade at dummy `quality_rank: 50.0`.
//! - **Graceful degradation**: superseded and Pareto-dominated candidates are
//!   demoted strictly behind frontier candidates — never hard-deleted — so an
//!   account whose only remaining healthy route is a legacy model still works.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::SystemTime;

use serde_json::{json, Map, Value};
use tofu_bytes_util::fs_safe::read_regular_nofollow_bounded;

use crate::aa_index::{AaDatasetIndex, AA_CACHE_SCHEMA, AA_CACHE_TTL_SECS};
use crate::creator_identity::{
    creator_family, strip_channel_tier_suffix, strip_routing_decoration,
};
use crate::json_util::as_finite_f64;

/// Maximum bounded disk size accepted for `aa_index/models.json` (matches
/// `tofu-front-host` and `provider_routing.rs`).
const AA_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Cached Artificial Analysis benchmark dataset with O(1) exact/variant lookup.
#[derive(Debug)]
pub struct AaCapabilitySnapshot {
    index: AaDatasetIndex,
    rows: Vec<Value>,
    fetched_at: f64,
}

impl AaCapabilitySnapshot {
    /// Construct a snapshot directly from parsed AA rows (used by disk loader
    /// and deterministic unit tests).
    pub fn from_rows(rows: Vec<Value>, fetched_at: f64) -> Self {
        let index = AaDatasetIndex::build(&rows);
        Self {
            index,
            rows,
            fetched_at,
        }
    }

    pub fn fetched_at(&self) -> f64 {
        self.fetched_at
    }

    pub fn rows(&self) -> &[Value] {
        &self.rows
    }

    pub fn index(&self) -> &AaDatasetIndex {
        &self.index
    }

    /// True when this snapshot is within the contracted `AA_CACHE_TTL_SECS`
    /// freshness window at `now_secs`.
    pub fn is_fresh(&self, now_secs: f64) -> bool {
        if !self.fetched_at.is_finite() || !now_secs.is_finite() {
            return false;
        }
        let age = now_secs - self.fetched_at;
        age.is_finite() && age <= AA_CACHE_TTL_SECS
    }

    /// Exact fresh AA Intelligence Index score for one canonical model.
    pub fn exact_intelligence(
        &self,
        creator_id: &str,
        model_id: &str,
        display_name: Option<&str>,
        now_secs: f64,
    ) -> Option<f64> {
        self.index.exact_intelligence(
            &self.rows,
            self.fetched_at,
            now_secs,
            creator_id,
            model_id,
            display_name,
        )
    }

    /// Exact fresh AA-reported factual release date for one canonical model
    /// when local catalog metadata lacks one.
    pub fn exact_release_date(
        &self,
        creator_id: &str,
        model_id: &str,
        display_name: Option<&str>,
        now_secs: f64,
    ) -> Option<(u16, u8, u8)> {
        if !self.is_fresh(now_secs) {
            return None;
        }
        let model = json!({
            "creator_id": creator_id,
            "model_id": model_id,
            "display_name": display_name.unwrap_or(""),
        });
        let idx = self.index.match_primary(&self.rows, &model)?;
        let raw = self.rows.get(idx)?.get("release_date")?.as_str()?;
        let parsed = parse_release_date_key(raw);
        (parsed != (0, 0, 0)).then_some(parsed)
    }
}

struct CachedAaEntry {
    modified: Option<SystemTime>,
    len: u64,
    snapshot: Arc<AaCapabilitySnapshot>,
}

fn aa_cache_store() -> &'static RwLock<HashMap<PathBuf, CachedAaEntry>> {
    static STORE: OnceLock<RwLock<HashMap<PathBuf, CachedAaEntry>>> = OnceLock::new();
    STORE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Load the owner/shared `aa_index/models.json` benchmark snapshot with exact
/// `(path, mtime, byte_len)` invalidation caching so hot routing paths never
/// re-parse JSON or rebuild `AaDatasetIndex` on every call.
///
/// Accepts `<data_root>`, `<data_root>/config`, or any parent directory layout
/// matching `tofu-front-host` and `tofu-core-rs`. Missing, symlinked, stale,
/// or malformed caches fail soft to `None`.
pub fn load_cached_aa_snapshot(root: &Path, now_secs: f64) -> Option<Arc<AaCapabilitySnapshot>> {
    if !now_secs.is_finite() {
        return None;
    }
    let mut roots = Vec::with_capacity(3);
    roots.push(root.to_path_buf());
    roots.push(root.join("config"));
    if let Some(parent) = root.parent() {
        roots.push(parent.to_path_buf());
    }

    for candidate_root in roots {
        let path = candidate_root.join("aa_index").join("models.json");
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let modified = meta.modified().ok();
        let len = meta.len();
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());

        if let Ok(guard) = aa_cache_store().read() {
            if let Some(entry) = guard.get(&key) {
                if entry.modified == modified && entry.len == len {
                    return entry
                        .snapshot
                        .is_fresh(now_secs)
                        .then(|| Arc::clone(&entry.snapshot));
                }
            }
        }

        let Ok(raw) = read_regular_nofollow_bounded(&path, AA_CACHE_MAX_BYTES) else {
            continue;
        };
        let Ok(Value::Object(cached)) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        if cached.get("schema").and_then(Value::as_i64) != Some(AA_CACHE_SCHEMA) {
            continue;
        }
        let Some(fetched_at) = cached.get("fetched_at").and_then(Value::as_f64) else {
            continue;
        };
        if !fetched_at.is_finite() {
            continue;
        }
        let Some(rows) = cached.get("models").and_then(Value::as_array) else {
            continue;
        };
        let snapshot = Arc::new(AaCapabilitySnapshot::from_rows(rows.clone(), fetched_at));
        if let Ok(mut guard) = aa_cache_store().write() {
            if guard.len() > 32 {
                guard.retain(|p, _| p.exists());
            }
            guard.insert(
                key,
                CachedAaEntry {
                    modified,
                    len,
                    snapshot: Arc::clone(&snapshot),
                },
            );
        }
        return snapshot.is_fresh(now_secs).then_some(snapshot);
    }
    None
}

/// Parse an ISO-8601 release date (`YYYY-MM-DD`, `YYYY-MM`, or `YYYY`) into a
/// monotonic `(year, month, day)` sort key. Missing or malformed dates yield
/// `(0, 0, 0)` so known releases always outrank undated entries.
pub fn parse_release_date_key(raw: &str) -> (u16, u8, u8) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (0, 0, 0);
    }
    let mut parts = trimmed.split('-');
    let Some(year) = parts
        .next()
        .filter(|s| s.len() == 4)
        .and_then(|s| s.parse::<u16>().ok())
    else {
        return (0, 0, 0);
    };
    let month = match parts.next() {
        None => 0,
        Some(m) => match m.parse::<u8>().ok().filter(|&v| (1..=12).contains(&v)) {
            Some(v) => v,
            None => return (0, 0, 0),
        },
    };
    let day = match parts.next() {
        None => 0,
        Some(d) => match d.parse::<u8>().ok().filter(|&v| (1..=31).contains(&v)) {
            Some(v) => v,
            None => return (0, 0, 0),
        },
    };
    (year, month, day)
}

/// Resolve factual release date from canonical model metadata, static
/// `model_info::op_release_date`, and finally fresh AA dataset evidence.
pub fn resolve_release_date_key(
    creator_id: &str,
    model_id: &str,
    display_name: Option<&str>,
    model: Option<&Map<String, Value>>,
    aa: Option<&AaCapabilitySnapshot>,
    now_secs: f64,
) -> (u16, u8, u8) {
    if let Some(m) = model {
        if let Some(rd) = m
            .get("registration_metadata")
            .and_then(|rm| rm.get("release_date"))
            .and_then(Value::as_str)
            .or_else(|| m.get("release_date").and_then(Value::as_str))
        {
            let key = parse_release_date_key(rd);
            if key != (0, 0, 0) {
                return key;
            }
        }
    }
    if !model_id.trim().is_empty() {
        if let Ok(Value::String(rd)) =
            crate::model_info::op_release_date(&json!({ "model": model_id }))
        {
            let key = parse_release_date_key(&rd);
            if key != (0, 0, 0) {
                return key;
            }
        }
    }
    if let Some(snap) = aa {
        if let Some(key) = snap.exact_release_date(creator_id, model_id, display_name, now_secs) {
            return key;
        }
    }
    (0, 0, 0)
}

/// Extract embedded AA intelligence score on an offering or model object if
/// present (e.g. `aa_score`, `aa_intelligence`, or `capability_profile.{aa_score,intelligence}`).
pub fn embedded_aa_intelligence(obj: &Map<String, Value>) -> Option<f64> {
    obj.get("aa_score")
        .or_else(|| obj.get("aa_intelligence"))
        .or_else(|| {
            obj.get("capability_profile")
                .and_then(Value::as_object)
                .and_then(|p| p.get("aa_score").or_else(|| p.get("intelligence")))
        })
        .and_then(as_finite_f64)
        .filter(|&v| v >= 0.0)
}

/// Resolve factual AA Intelligence Index score for one candidate from embedded
/// metadata or a fresh [`AaCapabilitySnapshot`].
pub fn resolve_aa_intelligence(
    creator_id: &str,
    model_id: &str,
    display_name: Option<&str>,
    offering: Option<&Map<String, Value>>,
    model: Option<&Map<String, Value>>,
    aa: Option<&AaCapabilitySnapshot>,
    now_secs: f64,
) -> Option<f64> {
    offering
        .and_then(embedded_aa_intelligence)
        .or_else(|| model.and_then(embedded_aa_intelligence))
        .or_else(|| {
            aa.and_then(|snap| {
                snap.exact_intelligence(creator_id, model_id, display_name, now_secs)
            })
        })
}

/// Input-weighted USD/1M price (`0.85 * input + 0.15 * output`, matching the
/// repository's standard agentic/compaction prompt-heavy weighting).
/// Normalizes paid subscription `$0` `actual_pricing` overrides to positive
/// `model.list_pricing` so flagship subscription offerings never masquerade as
/// free under `ValueFirst`. Returns `Some(0.0)` for explicitly declared free
/// offerings (or genuinely zero-priced local models lacking positive list
/// pricing), and `None` when pricing is unknown.
pub fn extract_weighted_usd_price(
    offering: Option<&Map<String, Value>>,
    model: Option<&Map<String, Value>>,
) -> Option<f64> {
    let parse_pair = |val: Option<&Value>| -> Option<f64> {
        let pricing = val.and_then(Value::as_object)?;
        if let Some(currency) = pricing.get("currency").and_then(Value::as_str) {
            if !currency.trim().is_empty() && !currency.eq_ignore_ascii_case("USD") {
                return None;
            }
        }
        let inp = pricing.get("input").and_then(as_finite_f64)?;
        let out = pricing.get("output").and_then(as_finite_f64)?;
        if inp >= 0.0 && out >= 0.0 {
            Some(0.85 * inp + 0.15 * out)
        } else {
            None
        }
    };
    let actual = offering.and_then(|o| parse_pair(o.get("actual_pricing")));
    if let Some(p) = actual.filter(|&v| v > 0.0) {
        return Some(p);
    }
    if offering.is_some_and(|o| {
        o.get("free_tier").and_then(Value::as_bool) == Some(true)
            || o.get("service_tier").and_then(Value::as_str) == Some("free")
    }) {
        return Some(0.0);
    }
    let list = model.and_then(|m| parse_pair(m.get("list_pricing")));
    if let Some(p) = list.filter(|&v| v > 0.0) {
        return Some(p);
    }
    actual.or(list)
}

// ---------------------------------------------------------------------------
// Structural same-lineage version parsing (zero hardcoded model lists)
// ---------------------------------------------------------------------------

/// Structural lineage key parsed from a canonical `(creator_id, model_id)`.
/// Two models share a lineage iff `(creator, stem)` are identical, allowing
/// factual version-supersession detection (`gemini-3.8-flash` supersedes
/// `gemini-3.5-flash`; `deepseek-v4.1-flash-1214` supersedes `1017`;
/// `step-5` supersedes `step-5-preview`) with zero hardcoded model lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelLineageKey {
    pub creator: String,
    pub stem: String,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub is_preview: bool,
    pub snapshot: u32,
}

impl ModelLineageKey {
    /// True when `self` is a strictly newer version, stability graduation
    /// (stable over preview at equal version), or newer dated snapshot of the
    /// exact same `(creator, stem)` lineage as `older`.
    pub fn supersedes(&self, older: &Self) -> bool {
        if self.creator != older.creator || self.stem != older.stem {
            return false;
        }
        let ver_self = (self.major, self.minor, self.patch);
        let ver_older = (older.major, older.minor, older.patch);
        if ver_self > ver_older {
            // A preview of a newer major/minor never supersedes a stable
            // model of the same lineage unless the older model is also preview.
            return !self.is_preview || older.is_preview;
        }
        if ver_self == ver_older {
            if !self.is_preview && older.is_preview {
                return true;
            }
            if self.is_preview == older.is_preview && self.snapshot > older.snapshot {
                return true;
            }
        }
        false
    }
}

fn is_generic_creator(creator: &str) -> bool {
    matches!(
        creator.trim().to_ascii_lowercase().as_str(),
        "" | "custom" | "unknown" | "local" | "other" | "opencode" | "openrouter"
    )
}

fn is_preview_marker(token: &str) -> bool {
    matches!(
        token,
        "preview" | "exp" | "experimental" | "beta" | "alpha" | "rc"
    )
}

fn parse_mmdd_or_yyyymmdd(token: &str) -> Option<u32> {
    if !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match token.len() {
        8 => {
            let y: u32 = token[0..4].parse().ok()?;
            let m: u32 = token[4..6].parse().ok()?;
            let d: u32 = token[6..8].parse().ok()?;
            if (2020..=2099).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                Some(y * 10000 + m * 100 + d)
            } else {
                None
            }
        }
        4 => {
            let m: u32 = token[0..2].parse().ok()?;
            let d: u32 = token[2..4].parse().ok()?;
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                Some(m * 100 + d)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_dotted_version(s: &str) -> Option<(u32, u32, u32, bool)> {
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    if parts
        .iter()
        .any(|p| p.is_empty() || p.len() > 2 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    // Reject leading-zero revision codes like `001` or `02` as primary version.
    if parts.len() == 1 && parts[0].len() > 1 && parts[0].starts_with('0') {
        return None;
    }
    let major = parts[0].parse::<u32>().ok()?;
    let minor = match parts.get(1) {
        Some(p) => p.parse::<u32>().ok()?,
        None => 0,
    };
    let patch = match parts.get(2) {
        Some(p) => p.parse::<u32>().ok()?,
        None => 0,
    };
    Some((major, minor, patch, parts.len() > 1))
}

fn split_alpha_prefix_version(token: &str) -> Option<(&str, (u32, u32, u32, bool))> {
    let bytes = token.as_bytes();
    let first_digit = bytes.iter().position(|b| b.is_ascii_digit())?;
    if first_digit == 0 {
        return None;
    }
    let prefix = &token[..first_digit];
    let rest = &token[first_digit..];
    if !prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    // Do not split tokens that have trailing alphabetic suffixes like `4o`, `7b`, `5v`.
    let parsed = parse_dotted_version(rest)?;
    Some((prefix, parsed))
}

/// Structurally parse a model's `(creator, lineage_stem, version, stability, snapshot)`.
/// Returns `None` for unversioned named lines (e.g. `gemini-helium`, `iceman`, `beam`)
/// where ranking relies on objective AA intelligence, release recency, and pricing.
pub fn parse_model_lineage(creator_id: &str, raw_model_id: &str) -> Option<ModelLineageKey> {
    let decorated = strip_routing_decoration(raw_model_id);
    let stripped = strip_channel_tier_suffix(decorated.trim());
    let bare = stripped.trim();
    if bare.is_empty() {
        return None;
    }
    let creator = if !is_generic_creator(creator_id) {
        creator_id.trim().to_ascii_lowercase()
    } else {
        creator_family(bare)?.to_owned()
    };
    if creator.is_empty() {
        return None;
    }

    let lower = bare.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split(['-', '_']).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return None;
    }

    let mut stem_parts: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut version: Option<(u32, u32, u32)> = None;
    let mut version_had_dot = false;
    let mut version_just_parsed = false;
    let mut is_preview = false;
    let mut snapshot: u32 = 0;

    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx];

        if is_preview_marker(tok) {
            is_preview = true;
            version_just_parsed = false;
            idx += 1;
            continue;
        }

        // Trailing YYYY-MM-DD or MM-YYYY date fragments (e.g. `-2025-06-05`, `-05-2025`).
        if version.is_some()
            && idx + 2 < tokens.len()
            && tokens[idx].len() == 4
            && tokens[idx + 1].len() == 2
            && tokens[idx + 2].len() == 2
            && tokens[idx].bytes().all(|b| b.is_ascii_digit())
            && tokens[idx + 1].bytes().all(|b| b.is_ascii_digit())
            && tokens[idx + 2].bytes().all(|b| b.is_ascii_digit())
        {
            if let (Ok(y), Ok(m), Ok(d)) = (
                tokens[idx].parse::<u32>(),
                tokens[idx + 1].parse::<u32>(),
                tokens[idx + 2].parse::<u32>(),
            ) {
                if (2020..=2099).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                    snapshot = snapshot.max(y * 10000 + m * 100 + d);
                    version_just_parsed = false;
                    idx += 3;
                    continue;
                }
            }
        }
        if version.is_some()
            && idx + 1 < tokens.len()
            && tokens[idx].len() == 2
            && tokens[idx + 1].len() == 2
            && tokens[idx].bytes().all(|b| b.is_ascii_digit())
            && tokens[idx + 1].bytes().all(|b| b.is_ascii_digit())
        {
            // Two-segment MM-DD snapshot suffix like `-05-06` or `-02-23`.
            if !version_just_parsed {
                if let (Ok(m), Ok(d)) = (tokens[idx].parse::<u32>(), tokens[idx + 1].parse::<u32>())
                {
                    if (1..=12).contains(&m) && (1..=31).contains(&d) {
                        snapshot = snapshot.max(m * 100 + d);
                        idx += 2;
                        continue;
                    }
                }
            }
        }

        if let Some(date_val) = parse_mmdd_or_yyyymmdd(tok) {
            if version.is_some() {
                snapshot = snapshot.max(date_val);
                version_just_parsed = false;
                idx += 1;
                continue;
            }
        }

        // Hyphenated minor version immediately following an integer major version
        // (e.g. `claude-sonnet-5-6`, `claude-opus-4-8`, `gpt-4-1`).
        if version_just_parsed
            && !version_had_dot
            && tok.len() <= 2
            && tok.bytes().all(|b| b.is_ascii_digit())
            && !(tok.len() > 1 && tok.starts_with('0'))
        {
            if let (Some((maj, 0, 0)), Ok(min)) = (version, tok.parse::<u32>()) {
                version = Some((maj, min, 0));
                version_had_dot = true;
                version_just_parsed = false;
                idx += 1;
                continue;
            }
        }

        version_just_parsed = false;

        if version.is_none() {
            // 1. Bare numeric / dotted-numeric token (`3.5`, `3.8`, `5`, `1.1`).
            if let Some((maj, min, pat, had_dot)) = parse_dotted_version(tok) {
                version = Some((maj, min, pat));
                version_had_dot = had_dot;
                version_just_parsed = true;
                idx += 1;
                continue;
            }
            // 2. Leading `v` + version (`v4`, `v4.1`, `v2.6`).
            if let Some(rest) = tok.strip_prefix('v') {
                if let Some((maj, min, pat, had_dot)) = parse_dotted_version(rest) {
                    version = Some((maj, min, pat));
                    version_had_dot = had_dot;
                    version_just_parsed = true;
                    idx += 1;
                    continue;
                }
            }
            // 3. Embedded alpha prefix + trailing numeric version (`qwen3.8`, `hy4`, `m4`, `k3.2`, `o3`).
            if let Some((prefix, (maj, min, pat, had_dot))) = split_alpha_prefix_version(tok) {
                stem_parts.push(prefix);
                version = Some((maj, min, pat));
                version_had_dot = had_dot;
                version_just_parsed = true;
                idx += 1;
                continue;
            }
        }

        // Ignore trailing bare numeric revision tags like `-001` after a version.
        if version.is_some()
            && tok.len() == 3
            && tok.starts_with('0')
            && tok.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(rev) = tok.parse::<u32>() {
                snapshot = snapshot.max(rev);
                idx += 1;
                continue;
            }
        }

        stem_parts.push(tok);
        idx += 1;
    }

    let (major, minor, patch) = version?;
    if stem_parts.is_empty() {
        return None;
    }
    Some(ModelLineageKey {
        creator,
        stem: stem_parts.join("-"),
        major,
        minor,
        patch,
        is_preview,
        snapshot,
    })
}

// ---------------------------------------------------------------------------
// Unified Capability Signals, Pareto Dominance & Ranking
// ---------------------------------------------------------------------------

/// Optimization goal for one automatic model-selection surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityGoal {
    /// Interactive / Coordinator / autonomous failover, review panels, visual
    /// audit, and CLI workers: maximize proven capability (AA intelligence &
    /// frontier recency) while demoting superseded/Pareto-dominated models and
    /// breaking equal-capability ties by lower channel tier and lower price.
    QualityFirst,
    /// Compaction, translation, `bulk_free`, watchdog, and `fast` swarm tiers:
    /// minimize real supply cost on the non-dominated Pareto frontier so
    /// obsolete/inferior legacy models (e.g. `gemini-3.5-flash`) never outrank
    /// strictly smarter & cheaper modern models (`muse-ember-1.1`,
    /// `deepseek-v4.1-flash-1214`, `kimi-k3.2-flash`, `gemini-3.8-flash`).
    ValueFirst,
}

/// Canonical factual capability record for one eligible candidate in a pool.
#[derive(Clone, Debug)]
pub struct CapabilityEntry {
    pub creator_id: String,
    pub model_id: String,
    pub lineage: Option<ModelLineageKey>,
    pub is_unverified: bool,
    pub is_auto_admitted: bool,
    pub is_speed_premium: bool,
    pub is_local_small: bool,
    pub channel_tier: u8,
    pub context_window: i64,
    pub aa_intelligence: Option<f64>,
    pub catalog_quality_rank: f64,
    pub release_date: (u16, u8, u8),
    pub weighted_price: Option<f64>,
    /// Computed by [`annotate_pool_dominance`]: a strictly newer same-lineage
    /// model exists in the eligible pool without capability/tier regression.
    pub lineage_superseded: bool,
    /// Computed by [`annotate_pool_dominance`]: a strictly stronger AND
    /// cheaper-or-equal frontier model exists in the eligible pool.
    pub pareto_dominated: bool,
}

impl CapabilityEntry {
    pub fn is_dominated_or_superseded(&self) -> bool {
        self.lineage_superseded || self.pareto_dominated
    }

    pub fn unpriced_rank(&self) -> u8 {
        u8::from(self.weighted_price.is_none())
    }

    pub fn price_for_sort(&self) -> f64 {
        self.weighted_price.unwrap_or(f64::INFINITY)
    }

    /// Quantized bucket key for round-robin provider diversification so
    /// frontier models across healthy providers interleave strictly ahead of
    /// dominated/superseded legacy models and unscored models.
    pub fn diversity_bucket_key(
        &self,
        goal: CapabilityGoal,
        any_aa_in_pool: bool,
    ) -> (bool, bool, bool, u8, u64, u8) {
        match goal {
            CapabilityGoal::ValueFirst => (
                self.is_speed_premium,
                self.is_dominated_or_superseded(),
                self.lineage_superseded,
                self.unpriced_rank(),
                {
                    let p = self.price_for_sort();
                    (if p == 0.0 { 0.0 } else { p }).to_bits()
                },
                self.channel_tier,
            ),
            CapabilityGoal::QualityFirst => {
                let (has_aa_rank, pareto_unscored, qual_bits) = if any_aa_in_pool {
                    match self.aa_intelligence {
                        Some(score) => (
                            0u8,
                            false,
                            (if score == 0.0 { 0.0 } else { score }).to_bits(),
                        ),
                        None => (
                            1u8,
                            self.pareto_dominated,
                            (if self.catalog_quality_rank == 0.0 {
                                0.0
                            } else {
                                self.catalog_quality_rank
                            })
                            .to_bits(),
                        ),
                    }
                } else {
                    (
                        0u8,
                        self.pareto_dominated,
                        (if self.catalog_quality_rank == 0.0 {
                            0.0
                        } else {
                            self.catalog_quality_rank
                        })
                        .to_bits(),
                    )
                };
                (
                    self.is_speed_premium,
                    self.lineage_superseded,
                    pareto_unscored,
                    has_aa_rank,
                    qual_bits,
                    self.channel_tier,
                )
            }
        }
    }
}

/// Annotate every entry in an already capability-compatible, healthy candidate
/// pool with exact zero-hyperparameter `lineage_superseded` and
/// `pareto_dominated` verdicts.
pub fn annotate_pool_dominance(entries: &mut [CapabilityEntry], goal: CapabilityGoal) {
    let n = entries.len();
    for entry in entries.iter_mut() {
        entry.lineage_superseded = false;
        entry.pareto_dominated = false;
    }
    if n <= 1 {
        return;
    }

    let mut superseded = vec![false; n];
    let mut dominated = vec![false; n];

    for i in 0..n {
        let a = &entries[i];
        for (j, b) in entries.iter().enumerate() {
            if i == j {
                continue;
            }
            // Only clean, verified, standard, non-tiny-local models can dominate.
            if b.is_speed_premium || b.is_unverified || b.is_local_small {
                continue;
            }
            // Never let a silently auto-admitted offering demote an owner-enabled offering.
            if !a.is_auto_admitted && b.is_auto_admitted {
                continue;
            }
            // Never let a worse (more expensive) supply channel tier demote a better tier.
            if b.channel_tier > a.channel_tier {
                continue;
            }
            // Note: every candidate in `entries` has already satisfied the caller's
            // `required_context` contract; do not block dominance on raw context_window
            // comparisons (which also suffer SI 1_000_000 vs IEC 1_048_576 discrepancies
            // such as `gemini-3.8-flash` vs `gemini-3.7-flash`).

            // 1. Same-lineage version/stability supersession (e.g. gemini-3.8-flash > gemini-3.5-flash,
            //    deepseek-v4.1-flash-1214 > deepseek-v4.1-flash-1017, step-5 > step-5-preview).
            if !superseded[i] {
                if let (Some(lin_a), Some(lin_b)) = (a.lineage.as_ref(), b.lineage.as_ref()) {
                    if lin_b.supersedes(lin_a) {
                        let aa_not_worse = match (b.aa_intelligence, a.aa_intelligence) {
                            (Some(ba), Some(aa)) => ba >= aa,
                            (None, Some(_)) => false,
                            _ => true,
                        };
                        let strictly_higher_aa = match (b.aa_intelligence, a.aa_intelligence) {
                            (Some(ba), Some(aa)) => ba > aa,
                            (Some(_), None) => true,
                            _ => false,
                        };
                        let price_ok = match goal {
                            CapabilityGoal::QualityFirst => true,
                            CapabilityGoal::ValueFirst => {
                                match (b.weighted_price, a.weighted_price) {
                                    (Some(bp), Some(ap)) => bp <= ap,
                                    (Some(_), None) => true,
                                    (None, Some(_)) => strictly_higher_aa,
                                    (None, None) => true,
                                }
                            }
                        };
                        if aa_not_worse && price_ok {
                            superseded[i] = true;
                        }
                    }
                }
            }

            // 2. Cross-model objective Pareto dominance:
            //    `b` is strictly stronger (proven AA intelligence) AND cheaper-or-equal
            //    (with known price) on a same-or-better channel tier & context window.
            if !dominated[i] {
                let strictly_stronger = match (b.aa_intelligence, a.aa_intelligence) {
                    (Some(ba), Some(aa)) => ba > aa,
                    (Some(_), None) => b.release_date >= a.release_date,
                    (None, _) => false,
                };
                let cheaper_or_equal = match (b.weighted_price, a.weighted_price) {
                    (Some(bp), Some(ap)) => bp <= ap,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if strictly_stronger && cheaper_or_equal {
                    dominated[i] = true;
                }
            }

            if superseded[i] && dominated[i] {
                break;
            }
        }
    }

    for i in 0..n {
        entries[i].lineage_superseded = superseded[i];
        entries[i].pareto_dominated = dominated[i];
    }
}

/// Deterministic comparator implementing the unified capability-ranking contract.
/// Call [`annotate_pool_dominance`] over the candidate slice before sorting.
pub fn compare_capability(
    a: &CapabilityEntry,
    b: &CapabilityEntry,
    goal: CapabilityGoal,
    any_aa_in_pool: bool,
) -> Ordering {
    // 1. Trust/consent/hygiene boundaries first.
    a.is_unverified
        .cmp(&b.is_unverified)
        .then_with(|| a.is_auto_admitted.cmp(&b.is_auto_admitted))
        .then_with(|| a.is_speed_premium.cmp(&b.is_speed_premium))
        .then_with(|| a.is_local_small.cmp(&b.is_local_small))
        .then_with(|| match goal {
            CapabilityGoal::QualityFirst => {
                // Never let a same-lineage superseded legacy model (e.g.
                // `gemini-3.5-flash` when `gemini-3.8-flash` is healthy)
                // outrank non-superseded candidates.
                a.lineage_superseded
                    .cmp(&b.lineage_superseded)
                    .then_with(|| {
                        if any_aa_in_pool {
                            // Proven AA-benchmarked models strictly precede
                            // unbenchmarked models; within AA-scored models, higher
                            // AA intelligence strictly wins (never letting a cheap
                            // low-AA model outrank a stronger flagship), with price
                            // and Pareto dominance breaking equal-AA ties.
                            b.aa_intelligence
                                .is_some()
                                .cmp(&a.aa_intelligence.is_some())
                                .then_with(|| match (a.aa_intelligence, b.aa_intelligence) {
                                    (Some(aa), Some(ba)) => ba
                                        .total_cmp(&aa)
                                        .then_with(|| a.pareto_dominated.cmp(&b.pareto_dominated))
                                        .then_with(|| a.channel_tier.cmp(&b.channel_tier))
                                        .then_with(|| a.unpriced_rank().cmp(&b.unpriced_rank()))
                                        .then_with(|| {
                                            a.price_for_sort().total_cmp(&b.price_for_sort())
                                        })
                                        .then_with(|| b.release_date.cmp(&a.release_date)),
                                    _ => a
                                        .pareto_dominated
                                        .cmp(&b.pareto_dominated)
                                        .then_with(|| b.release_date.cmp(&a.release_date))
                                        .then_with(|| {
                                            b.catalog_quality_rank
                                                .total_cmp(&a.catalog_quality_rank)
                                        })
                                        .then_with(|| a.channel_tier.cmp(&b.channel_tier))
                                        .then_with(|| a.unpriced_rank().cmp(&b.unpriced_rank()))
                                        .then_with(|| {
                                            a.price_for_sort().total_cmp(&b.price_for_sort())
                                        }),
                                })
                        } else {
                            a.pareto_dominated
                                .cmp(&b.pareto_dominated)
                                .then_with(|| {
                                    b.catalog_quality_rank.total_cmp(&a.catalog_quality_rank)
                                })
                                .then_with(|| a.channel_tier.cmp(&b.channel_tier))
                                .then_with(|| b.release_date.cmp(&a.release_date))
                                .then_with(|| a.unpriced_rank().cmp(&b.unpriced_rank()))
                                .then_with(|| a.price_for_sort().total_cmp(&b.price_for_sort()))
                        }
                    })
            }
            CapabilityGoal::ValueFirst => a
                // Frontier / non-superseded models strictly ahead of Pareto-
                // dominated or same-lineage superseded legacy models.
                // Compare objective market price BEFORE channel_tier so a
                // flagship subscription (`oauth_codex` `gpt-6.3-astra`) never
                // outranks genuinely cheap flash models under ValueFirst;
                // channel_tier breaks ties at equal price.
                .is_dominated_or_superseded()
                .cmp(&b.is_dominated_or_superseded())
                .then_with(|| a.lineage_superseded.cmp(&b.lineage_superseded))
                .then_with(|| a.unpriced_rank().cmp(&b.unpriced_rank()))
                .then_with(|| a.price_for_sort().total_cmp(&b.price_for_sort()))
                .then_with(|| a.channel_tier.cmp(&b.channel_tier))
                .then_with(|| {
                    if any_aa_in_pool {
                        b.aa_intelligence
                            .is_some()
                            .cmp(&a.aa_intelligence.is_some())
                            .then_with(|| match (a.aa_intelligence, b.aa_intelligence) {
                                (Some(aa), Some(ba)) => ba.total_cmp(&aa),
                                _ => Ordering::Equal,
                            })
                    } else {
                        Ordering::Equal
                    }
                })
                .then_with(|| b.catalog_quality_rank.total_cmp(&a.catalog_quality_rank))
                .then_with(|| b.release_date.cmp(&a.release_date)),
        })
}

/// Helper to build a [`CapabilityEntry`] from a model/offering JSON pair and
/// optional fresh AA snapshot.
#[allow(clippy::too_many_arguments)]
pub fn build_capability_entry(
    creator_id: &str,
    model_id: &str,
    display_name: Option<&str>,
    offering: Option<&Map<String, Value>>,
    model: Option<&Map<String, Value>>,
    is_unverified: bool,
    is_auto_admitted: bool,
    is_speed_premium: bool,
    is_local_small: bool,
    channel_tier: u8,
    context_window: i64,
    weighted_price: Option<f64>,
    aa: Option<&AaCapabilitySnapshot>,
    now_secs: f64,
) -> CapabilityEntry {
    let aa_intelligence = resolve_aa_intelligence(
        creator_id,
        model_id,
        display_name,
        offering,
        model,
        aa,
        now_secs,
    );
    let catalog_quality_rank = model
        .and_then(|m| m.get("quality_rank"))
        .and_then(as_finite_f64)
        .unwrap_or(0.0);
    let release_date =
        resolve_release_date_key(creator_id, model_id, display_name, model, aa, now_secs);
    let lineage = parse_model_lineage(creator_id, model_id);
    CapabilityEntry {
        creator_id: creator_id.to_owned(),
        model_id: model_id.to_owned(),
        lineage,
        is_unverified,
        is_auto_admitted,
        is_speed_premium,
        is_local_small,
        channel_tier,
        context_window,
        aa_intelligence,
        catalog_quality_rank,
        release_date,
        weighted_price,
        lineage_superseded: false,
        pareto_dominated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_aa_snapshot(now: f64) -> AaCapabilitySnapshot {
        AaCapabilitySnapshot::from_rows(
            vec![
                json!({"aa_slug": "gpt-6-3-astra", "aa_name": "GPT-6.3 Astra (Max)", "aa_creator": "OpenAI", "intelligence": 61.0, "release_date": "2026-12-11"}),
                json!({"aa_slug": "gemini-4-neon", "aa_name": "Gemini 4 Neon (Xhigh)", "aa_creator": "Google", "intelligence": 59.0, "release_date": "2026-11-18"}),
                json!({"aa_slug": "gemini-helium", "aa_name": "Gemini Helium (Xhigh)", "aa_creator": "Google", "intelligence": 55.0, "release_date": "2026-12-18"}),
                json!({"aa_slug": "gemini-4-hydrogen", "aa_name": "Gemini 4 Hydrogen (Xhigh)", "aa_creator": "Google", "intelligence": 50.0, "release_date": "2026-11-12"}),
                json!({"aa_slug": "kimi-k3-2-flash", "aa_name": "Kimi K3.2 Flash (Max)", "aa_creator": "Kimi", "intelligence": 43.0, "release_date": "2026-12-21"}),
                json!({"aa_slug": "deepseek-v4-1-flash", "aa_name": "DeepSeek V4.1 Flash 1214 (Max)", "aa_creator": "DeepSeek", "intelligence": 38.0, "release_date": "2026-12-14"}),
                json!({"aa_slug": "muse-ember-1-1", "aa_name": "Muse Ember 1.1 (Max)", "aa_creator": "Meta", "intelligence": 37.0, "release_date": "2026-12-08"}),
                json!({"aa_slug": "gemini-3-8-flash", "aa_name": "Gemini 3.8 Flash (High)", "aa_creator": "Google", "intelligence": null, "release_date": "2026-09-02"}),
                json!({"aa_slug": "gemini-3-5-flash", "aa_name": "Gemini 3.5 Flash (High)", "aa_creator": "Google", "intelligence": null, "release_date": "2026-05-19"}),
                json!({"aa_slug": "gemini-3-5-flash-lite", "aa_name": "Gemini 3.5 Flash-Lite", "aa_creator": "Google", "intelligence": null, "release_date": "2026-07-21"}),
            ],
            now,
        )
    }

    #[test]
    fn lineage_parser_detects_real_upgrades_without_cross_tier_false_positives() {
        let g35 = parse_model_lineage("google", "gemini-3.5-flash").unwrap();
        let g36 = parse_model_lineage("google", "gemini-3.6-flash").unwrap();
        let g38 = parse_model_lineage("google", "models/gemini-3.8-flash").unwrap();
        let g3p = parse_model_lineage("google", "gemini-3-flash-preview").unwrap();
        let g35l = parse_model_lineage("google", "gemini-3.5-flash-lite").unwrap();
        let g4n = parse_model_lineage("google", "gemini-4-neon").unwrap();
        let g4h = parse_model_lineage("google", "gemini-4-hydrogen").unwrap();

        assert!(g38.supersedes(&g35));
        assert!(g38.supersedes(&g36));
        assert!(g38.supersedes(&g3p));
        assert!(!g35.supersedes(&g38));
        // Distinct tiers/lines never falsely supersede one another.
        assert!(!g38.supersedes(&g35l));
        assert!(!g35l.supersedes(&g35));
        assert!(!g4n.supersedes(&g4h));
        assert!(parse_model_lineage("google", "gemini-helium").is_none());

        // Dated snapshots & preview -> stable graduation.
        let ds1017 = parse_model_lineage("deepseek", "deepseek-v4.1-flash-1017").unwrap();
        let ds1214 = parse_model_lineage("deepseek", "deepseek-v4.1-flash-1214").unwrap();
        assert!(ds1214.supersedes(&ds1017));
        assert!(!ds1017.supersedes(&ds1214));

        let step_prev = parse_model_lineage("stepfun", "step-5-preview").unwrap();
        let step_stable = parse_model_lineage("stepfun", "step-5").unwrap();
        assert!(step_stable.supersedes(&step_prev));
        assert!(!step_prev.supersedes(&step_stable));

        // Hyphenated major-minor versions & parameter-size isolation.
        let cs46 = parse_model_lineage("anthropic", "claude-sonnet-4-6").unwrap();
        let cs55 = parse_model_lineage("anthropic", "claude-sonnet-5-5").unwrap();
        let cs56 = parse_model_lineage("anthropic", "claude-sonnet-5-6").unwrap();
        assert!(cs56.supersedes(&cs55));
        assert!(cs55.supersedes(&cs46));

        let q27b = parse_model_lineage("alibaba", "qwen3.8-27b").unwrap();
        let qmax = parse_model_lineage("alibaba", "qwen3.8-max").unwrap();
        let q4max = parse_model_lineage("alibaba", "qwen4-max").unwrap();
        assert!(q4max.supersedes(&qmax));
        assert!(!q4max.supersedes(&q27b));

        let k27 = parse_model_lineage("moonshot", "kimi-k2.7-code").unwrap();
        let k31 = parse_model_lineage("moonshot", "kimi-k3.1-pro").unwrap();
        assert!(!k31.supersedes(&k27));
    }

    #[test]
    fn pareto_dominance_and_lineage_supersession_demote_gemini_35_flash_in_both_modes() {
        let now = 1_800_000_000.0;
        let aa = sample_aa_snapshot(now);
        let mk = |creator: &str, id: &str, tier: u8, price: f64, ctx: i64| {
            let m = json!({"quality_rank": 50.0});
            build_capability_entry(
                creator,
                id,
                None,
                None,
                m.as_object(),
                false,
                false,
                false,
                false,
                tier,
                ctx,
                Some(price),
                Some(&aa),
                now,
            )
        };
        let mut quality_pool = vec![
            mk("google", "gemini-3.5-flash", 1, 2.61, 1_000_000),
            mk("google", "gemini-3.5-flash-lite", 1, 0.63, 1_000_000),
            mk("google", "gemini-3.8-flash", 1, 2.40, 1_000_000),
            mk("google", "gemini-helium", 1, 2.40, 1_048_576),
            mk("google", "gemini-4-neon", 1, 4.80, 1_048_576),
            mk("deepseek", "deepseek-v4.1-flash-1214", 0, 0.22, 1_048_576),
            mk("meta", "muse-ember-1.1", 0, 0.11, 1_048_576),
        ];
        annotate_pool_dominance(&mut quality_pool, CapabilityGoal::QualityFirst);
        let any_aa = quality_pool.iter().any(|e| e.aa_intelligence.is_some());
        quality_pool.sort_by(|a, b| compare_capability(a, b, CapabilityGoal::QualityFirst, any_aa));

        let g35 = quality_pool
            .iter()
            .find(|e| e.model_id == "gemini-3.5-flash")
            .unwrap();
        assert!(g35.lineage_superseded);
        assert!(g35.pareto_dominated);
        let g35l = quality_pool
            .iter()
            .find(|e| e.model_id == "gemini-3.5-flash-lite")
            .unwrap();
        assert!(g35l.pareto_dominated);

        let q_ids: Vec<&str> = quality_pool.iter().map(|e| e.model_id.as_str()).collect();
        // Frontier AA-scored models come first, highest intelligence first;
        // legacy gemini-3.5-flash is dead last!
        assert_eq!(q_ids[0], "gemini-4-neon");
        assert_eq!(q_ids[1], "gemini-helium");
        assert_eq!(q_ids[2], "deepseek-v4.1-flash-1214");
        assert_eq!(q_ids[3], "muse-ember-1.1");
        assert_eq!(*q_ids.last().unwrap(), "gemini-3.5-flash");

        // ValueFirst mode: muse-ember-1.1 ($0.11, AA=37) and deepseek-v4.1-flash-1214 ($0.22, AA=38)
        // win strictly ahead of legacy gemini-3.5-flash-lite ($0.63) and gemini-3.5-flash ($2.61).
        let mut value_pool = quality_pool.clone();
        annotate_pool_dominance(&mut value_pool, CapabilityGoal::ValueFirst);
        value_pool.sort_by(|a, b| compare_capability(a, b, CapabilityGoal::ValueFirst, any_aa));
        let v_ids: Vec<&str> = value_pool.iter().map(|e| e.model_id.as_str()).collect();
        assert_eq!(v_ids[0], "muse-ember-1.1");
        assert_eq!(v_ids[1], "deepseek-v4.1-flash-1214");
        assert_eq!(*v_ids.last().unwrap(), "gemini-3.5-flash");
    }

    #[test]
    fn unscored_legacy_dummy_quality_rank_never_beats_aa_scored_model() {
        let now = 1_800_000_000.0;
        let aa = sample_aa_snapshot(now);
        // Even if a legacy model carries dummy `quality_rank: 90.0` (e.g. legacy OpenAI
        // default) while `deepseek-v4.1-flash-1214` has AA=38 and `quality_rank: 50.0`,
        // AA-benchmarked models strictly outrank unscored placeholder ranks.
        let legacy_m = json!({"quality_rank": 90.0});
        let ds_m = json!({"quality_rank": 50.0});
        let mut pool = vec![
            build_capability_entry(
                "google",
                "gemini-3.5-flash",
                None,
                None,
                legacy_m.as_object(),
                false,
                false,
                false,
                false,
                1,
                1_000_000,
                Some(2.61),
                Some(&aa),
                now,
            ),
            build_capability_entry(
                "deepseek",
                "deepseek-v4.1-flash-1214",
                None,
                None,
                ds_m.as_object(),
                false,
                false,
                false,
                false,
                0,
                1_048_576,
                Some(0.22),
                Some(&aa),
                now,
            ),
        ];
        annotate_pool_dominance(&mut pool, CapabilityGoal::QualityFirst);
        pool.sort_by(|a, b| compare_capability(a, b, CapabilityGoal::QualityFirst, true));
        assert_eq!(pool[0].model_id, "deepseek-v4.1-flash-1214");
        assert_eq!(pool[1].model_id, "gemini-3.5-flash");
    }

    #[test]
    fn cached_aa_loader_reuses_snapshot_and_invalidates_on_file_update() {
        let base = std::env::temp_dir().join(format!(
            "tofu-aa-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let aa_dir = base.join("aa_index");
        std::fs::create_dir_all(&aa_dir).unwrap();
        let now = 1_800_000_000.0;
        let p = aa_dir.join("models.json");
        std::fs::write(
            &p,
            serde_json::to_vec(&json!({
                "schema": AA_CACHE_SCHEMA,
                "fetched_at": now,
                "models": [
                    {"aa_slug": "gemini-helium", "aa_name": "Gemini Helium (Xhigh)", "aa_creator": "Google", "intelligence": 55.0}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let first = load_cached_aa_snapshot(&base, now + 10.0).expect("first load");
        let second = load_cached_aa_snapshot(&base, now + 20.0).expect("cached hit");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(
            first.exact_intelligence("google", "gemini-helium", None, now + 10.0),
            Some(55.0)
        );
        // Stale past TTL returns None without panicking.
        assert!(load_cached_aa_snapshot(&base, now + AA_CACHE_TTL_SECS + 1.0).is_none());

        // Writing a different-length payload invalidates the cached snapshot cleanly.
        std::fs::write(
            &p,
            serde_json::to_vec(&json!({
                "schema": AA_CACHE_SCHEMA,
                "fetched_at": now + 100.0,
                "models": [
                    {"aa_slug": "gemini-helium", "aa_name": "Gemini Helium (Xhigh)", "aa_creator": "Google", "intelligence": 58.5},
                    {"aa_slug": "muse-ember-1-1", "aa_name": "Muse Ember 1.1 (Max)", "aa_creator": "Meta", "intelligence": 37.0}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let third = load_cached_aa_snapshot(&base, now + 110.0).expect("reloaded");
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(
            third.exact_intelligence("google", "gemini-helium", None, now + 110.0),
            Some(58.5)
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
