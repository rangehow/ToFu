//! Pre-spend cost quoting, approval-token verification, and append-only spend ledger
//! enforcement for cinema media generation (`image`, `video`, `audio`).
//!
//! Pricing authority: embeds `lib/model_info/media_model_facts.json` directly so the
//! quote engine NEVER invents prices. Models without an official verified rate either
//! require an owner-provided `explicit_unit_price_usd` or surface `pricing_known: false`
//! with an explicit human confirmation requirement.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const OFFICIAL_MEDIA_FACTS_JSON: &str =
    include_str!("../../../../../lib/model_info/media_model_facts.json");

#[derive(Clone, Debug, Deserialize)]
struct MediaFactsCatalog {
    models: Vec<MediaFactEntry>,
}

#[derive(Clone, Debug, Deserialize)]
struct MediaFactEntry {
    creator_id: String,
    model_id: String,
    kind: String,
    #[serde(default)]
    media_pricing: Option<MediaPricing>,
}

#[derive(Clone, Debug, Deserialize)]
struct MediaPricing {
    #[allow(dead_code)]
    currency: String,
    rates: Vec<MediaRate>,
}

#[derive(Clone, Debug, Deserialize)]
struct MediaRate {
    unit: String,
    price: f64,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    estimated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSpendKind {
    Image,
    Video,
    Audio,
    Speech,
}

impl MediaSpendKind {
    fn fact_kind(&self) -> &'static str {
        match self {
            Self::Image => "image_generation",
            Self::Video => "video_generation",
            Self::Audio => "audio_generation",
            Self::Speech => "tts",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CostQuoteItem {
    pub kind: MediaSpendKind,
    pub creator_id: String,
    pub model_id: String,
    #[serde(default)]
    pub tier: Option<String>,
    /// Number of images, clips, or audio requests.
    #[serde(default = "default_count")]
    pub count: usize,
    /// Duration per clip in seconds (used when rate unit is `per_second`).
    #[serde(default)]
    pub duration_s: Option<f64>,
    /// Optional owner-verified unit rate USD for models not listed in `media_model_facts.json`.
    #[serde(default)]
    pub explicit_unit_price_usd: Option<f64>,
}

fn default_count() -> usize {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CostQuoteRequest {
    pub items: Vec<CostQuoteItem>,
    /// Multiplier for expected retry ceiling (default `1.5`, clamped to `[1.0, 5.0]`).
    #[serde(default = "default_retry_multiplier")]
    pub retry_multiplier: f64,
    #[serde(default)]
    pub budget_cap_usd: Option<f64>,
    #[serde(default)]
    pub project_dir: Option<String>,
}

fn default_retry_multiplier() -> f64 {
    1.5
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalToken {
    pub quote_hash: String,
    pub approved_by: String,
    pub max_usd: f64,
    pub issued_at_ms: u64,
    pub signature: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub timestamp_ms: u64,
    pub owner_id: String,
    pub quote_hash: String,
    pub kind: MediaSpendKind,
    pub creator_id: String,
    pub model_id: String,
    pub units: f64,
    pub cost_usd: f64,
    #[serde(default)]
    pub provider_request_id: Option<String>,
}

fn load_catalog() -> MediaFactsCatalog {
    serde_json::from_str(OFFICIAL_MEDIA_FACTS_JSON)
        .unwrap_or(MediaFactsCatalog { models: Vec::new() })
}

fn find_rate<'a>(
    catalog: &'a MediaFactsCatalog,
    creator_id: &str,
    model_id: &str,
    tier: Option<&str>,
) -> Option<(&'a MediaFactEntry, &'a MediaRate)> {
    let entry = catalog.models.iter().find(|m| {
        m.creator_id.eq_ignore_ascii_case(creator_id) && m.model_id.eq_ignore_ascii_case(model_id)
    })?;
    let pricing = entry.media_pricing.as_ref()?;
    if pricing.rates.is_empty() {
        return None;
    }
    if let Some(wanted) = tier {
        let wanted_l = wanted.to_lowercase();
        if let Some(hit) = pricing.rates.iter().find(|r| {
            r.tier
                .as_deref()
                .map(|t| t.to_lowercase().contains(&wanted_l))
                .unwrap_or(false)
        }) {
            return Some((entry, hit));
        }
    }
    // Prefer median/lowest non-zero rate deterministically if tier wasn't specified.
    let best = pricing
        .rates
        .iter()
        .min_by(|a, b| a.price.total_cmp(&b.price))?;
    Some((entry, best))
}

fn find_cheaper_alternative(
    catalog: &MediaFactsCatalog,
    kind: &MediaSpendKind,
    current_unit_price: f64,
    current_model: &str,
) -> Option<Value> {
    let target_kind = kind.fact_kind();
    let mut best: Option<(&MediaFactEntry, &MediaRate)> = None;
    for m in &catalog.models {
        if m.kind != target_kind {
            continue;
        }
        let Some(pricing) = &m.media_pricing else {
            continue;
        };
        for r in &pricing.rates {
            if r.price <= 0.0 || r.price >= current_unit_price * 0.92 {
                continue;
            }
            if m.model_id.eq_ignore_ascii_case(current_model) && r.price >= current_unit_price {
                continue;
            }
            if best.map(|(_, br)| r.price < br.price).unwrap_or(true) {
                best = Some((m, r));
            }
        }
    }
    best.map(|(m, r)| {
        json!({
            "creator_id": m.creator_id,
            "model_id": m.model_id,
            "tier": r.tier,
            "unit": r.unit,
            "unit_price_usd": r.price,
        })
    })
}

/// Produce an itemised pre-spend cost quote, retry ceiling, cheaper verified option,
/// and deterministic `quote_hash` that can be signed into an `ApprovalToken`.
pub fn build_cost_quote(req: &CostQuoteRequest) -> io::Result<Value> {
    let catalog = load_catalog();
    let retry_mult = req.retry_multiplier.clamp(1.0, 5.0);

    let mut line_items = Vec::with_capacity(req.items.len());
    let mut base_total_usd = 0.0f64;
    let mut all_pricing_known = true;
    let mut cheaper_alternatives = Vec::new();

    for item in &req.items {
        let count = item.count.max(1);
        let resolved = find_rate(
            &catalog,
            &item.creator_id,
            &item.model_id,
            item.tier.as_deref(),
        );
        let (unit, unit_price, pricing_source, estimated, matched_tier) =
            if let Some((_, rate)) = resolved {
                (
                    rate.unit.clone(),
                    Some(rate.price),
                    "official_media_model_facts",
                    rate.estimated,
                    rate.tier.clone(),
                )
            } else if let Some(explicit) = item.explicit_unit_price_usd {
                let unit_name = match item.kind {
                    MediaSpendKind::Image => "per_image",
                    MediaSpendKind::Video => {
                        if item.duration_s.is_some() {
                            "per_second"
                        } else {
                            "per_request"
                        }
                    }
                    MediaSpendKind::Audio | MediaSpendKind::Speech => "per_request",
                };
                (
                    unit_name.to_string(),
                    Some(explicit.max(0.0)),
                    "owner_explicit_rate",
                    true,
                    item.tier.clone(),
                )
            } else {
                all_pricing_known = false;
                (
                    "unknown".to_string(),
                    None,
                    "unverified_requires_owner_rate",
                    true,
                    item.tier.clone(),
                )
            };

        let units = if unit == "per_second" {
            count as f64 * item.duration_s.unwrap_or(5.0).max(0.1)
        } else {
            count as f64
        };
        let subtotal_usd = unit_price.map(|p| (p * units * 10000.0).round() / 10000.0);
        if let Some(sub) = subtotal_usd {
            base_total_usd += sub;
            if let Some(p) = unit_price {
                if let Some(alt) = find_cheaper_alternative(&catalog, &item.kind, p, &item.model_id)
                {
                    cheaper_alternatives.push(json!({
                        "for_model": format!("{}/{}", item.creator_id, item.model_id),
                        "alternative": alt,
                    }));
                }
            }
        }

        line_items.push(json!({
            "kind": item.kind,
            "creator_id": item.creator_id,
            "model_id": item.model_id,
            "tier": matched_tier,
            "count": count,
            "duration_s": item.duration_s,
            "unit": unit,
            "units": (units * 1000.0).round() / 1000.0,
            "unit_price_usd": unit_price,
            "subtotal_usd": subtotal_usd,
            "pricing_source": pricing_source,
            "estimated": estimated,
        }));
    }

    let base_total_usd = (base_total_usd * 10000.0).round() / 10000.0;
    let retry_ceiling_usd = (base_total_usd * retry_mult * 10000.0).round() / 10000.0;

    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(&line_items)?);
    hasher.update(format!(":{retry_mult:.3}").as_bytes());
    let quote_hash = hex::encode(hasher.finalize());

    let exceeds_cap = req
        .budget_cap_usd
        .map(|cap| retry_ceiling_usd > cap + 1e-6)
        .unwrap_or(false);

    let quote = json!({
        "ok": true,
        "quote_hash": quote_hash,
        "currency": "USD",
        "pricing_known": all_pricing_known,
        "base_total_usd": base_total_usd,
        "retry_multiplier": retry_mult,
        "retry_ceiling_usd": retry_ceiling_usd,
        "budget_cap_usd": req.budget_cap_usd,
        "exceeds_budget_cap": exceeds_cap,
        "requires_human_approval": true,
        "project_dir": req.project_dir,
        "items": line_items,
        "cheaper_alternatives": cheaper_alternatives,
        "notes": if !all_pricing_known {
            "One or more requested models have no verified official list price in lib/model_info/media_model_facts.json; supply explicit_unit_price_usd from your provider console or confirm cap manually before spending."
        } else if exceeds_cap {
            "Retry ceiling exceeds budget_cap_usd; reduce clip count/duration, switch to a cheaper alternative, or raise the approved cap."
        } else {
            "Present this quote and retry ceiling to the user before invoking paid media generation."
        }
    });

    if let Some(dir) = &req.project_dir {
        let p = Path::new(dir);
        std::fs::create_dir_all(p)?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(p.join("quotes.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(&quote)?)?;
    }

    Ok(quote)
}

fn compute_approval_signature(
    quote_hash: &str,
    approved_by: &str,
    max_usd: f64,
    issued_at_ms: u64,
) -> String {
    let mut h = Sha256::new();
    h.update(b"tofu-cinema-approval-v1:");
    h.update(quote_hash.as_bytes());
    h.update(b":");
    h.update(approved_by.as_bytes());
    h.update(b":");
    h.update(format!("{max_usd:.4}:{issued_at_ms}").as_bytes());
    hex::encode(h.finalize())
}

/// Issue a verifiable approval token bound to a specific `quote_hash` and `max_usd` cap.
pub fn issue_approval_token(quote_hash: &str, approved_by: &str, max_usd: f64) -> ApprovalToken {
    let issued_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let signature = compute_approval_signature(quote_hash, approved_by, max_usd, issued_at_ms);
    ApprovalToken {
        quote_hash: quote_hash.to_string(),
        approved_by: approved_by.to_string(),
        max_usd,
        issued_at_ms,
        signature,
    }
}

/// Verify that an approval token matches the expected quote and covers `estimated_usd`.
pub fn verify_approval_token(
    token: &ApprovalToken,
    expected_quote_hash: &str,
    estimated_usd: f64,
) -> Result<(), String> {
    if token.quote_hash != expected_quote_hash {
        return Err(format!(
            "approval token quote_hash mismatch (expected {}, got {})",
            expected_quote_hash, token.quote_hash
        ));
    }
    if token.approved_by.trim().is_empty() {
        return Err("approval token missing approved_by identity".to_string());
    }
    let expected_sig = compute_approval_signature(
        &token.quote_hash,
        &token.approved_by,
        token.max_usd,
        token.issued_at_ms,
    );
    if token.signature != expected_sig {
        return Err("approval token signature verification failed".to_string());
    }
    if estimated_usd > token.max_usd + 1e-6 {
        return Err(format!(
            "estimated spend ${estimated_usd:.4} exceeds approved cap ${:.4}",
            token.max_usd
        ));
    }
    Ok(())
}

/// Persist a server-signed `ApprovalToken` into `<project_dir>/approvals.json`
/// atomically so paid media generation tools can verify owner approval by
/// `quote_hash` without requiring the LLM to transcribe 64-char signatures.
pub fn save_approval_record(project_dir: &Path, token: &ApprovalToken) -> io::Result<PathBuf> {
    std::fs::create_dir_all(project_dir)?;
    let path = project_dir.join("approvals.json");
    let mut records: BTreeMap<String, ApprovalToken> = if path.is_file() {
        let raw = std::fs::read(&path)?;
        serde_json::from_slice(&raw).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    records.insert(token.quote_hash.clone(), token.clone());
    let tmp = project_dir.join(format!(
        ".approvals.{}.{}.tmp",
        std::process::id(),
        token.issued_at_ms
    ));
    let body = serde_json::to_vec_pretty(&records)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Look up a persisted `ApprovalToken` for `quote_hash` from `<project_dir>/approvals.json`.
pub fn load_approval_record(
    project_dir: &Path,
    quote_hash: &str,
) -> io::Result<Option<ApprovalToken>> {
    let path = project_dir.join("approvals.json");
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read(&path)?;
    let records: BTreeMap<String, ApprovalToken> = serde_json::from_slice(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid approvals.json: {e}"),
        )
    })?;
    Ok(records.get(quote_hash).cloned())
}

/// List all persisted `ApprovalToken` records under `<project_dir>/approvals.json`,
/// ordered by `issued_at_ms` ascending.
pub fn list_approval_records(project_dir: &Path) -> io::Result<Vec<ApprovalToken>> {
    let path = project_dir.join("approvals.json");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read(&path)?;
    let records: BTreeMap<String, ApprovalToken> = serde_json::from_slice(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid approvals.json: {e}"),
        )
    })?;
    let mut out: Vec<ApprovalToken> = records.into_values().collect();
    out.sort_by_key(|t| t.issued_at_ms);
    Ok(out)
}

/// Read total recorded spend (USD) from `<project_dir>/ledger.jsonl`.
pub fn read_ledger_total_usd(project_dir: &Path) -> io::Result<(f64, usize)> {
    let path = project_dir.join("ledger.jsonl");
    if !path.is_file() {
        return Ok((0.0, 0));
    }
    let file = std::fs::File::open(path)?;
    let reader = io::BufReader::new(file);
    let mut total = 0.0f64;
    let mut count = 0usize;
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<LedgerEntry>(trimmed) {
            total += entry.cost_usd.max(0.0);
            count += 1;
        }
    }
    Ok(((total * 10000.0).round() / 10000.0, count))
}

/// Enforce `budget_cap_usd` against `<project_dir>/ledger.jsonl` and append `entry`
/// atomically if within budget. Refuses spend if `current + entry.cost_usd > cap`.
pub fn record_spend_and_check_budget(
    project_dir: &Path,
    entry: &LedgerEntry,
    budget_cap_usd: Option<f64>,
) -> io::Result<Value> {
    std::fs::create_dir_all(project_dir)?;
    let (spent_before, count_before) = read_ledger_total_usd(project_dir)?;
    let projected = ((spent_before + entry.cost_usd.max(0.0)) * 10000.0).round() / 10000.0;

    if let Some(cap) = budget_cap_usd {
        if projected > cap + 1e-6 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "budget gate refused spend: cumulative ${projected:.4} would exceed cap ${cap:.4} (already spent ${spent_before:.4})"
                ),
            ));
        }
    }

    let ledger_path = project_dir.join("ledger.jsonl");
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ledger_path)?;
    writeln!(f, "{}", serde_json::to_string(entry)?)?;

    Ok(json!({
        "ok": true,
        "ledger_path": ledger_path.to_string_lossy(),
        "entries": count_before + 1,
        "spent_before_usd": spent_before,
        "entry_cost_usd": entry.cost_usd,
        "cumulative_usd": projected,
        "budget_cap_usd": budget_cap_usd,
        "remaining_usd": budget_cap_usd.map(|c| ((c - projected).max(0.0) * 10000.0).round() / 10000.0),
    }))
}
