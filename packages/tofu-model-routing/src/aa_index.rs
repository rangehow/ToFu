//! Artificial Analysis dataset identity, reasoning-effort and evidence helpers.
//!
//! The public AA dataset publishes one row per reasoning-depth variant (for
//! example `GPT-6.3 Astra (Low)` / `(Medium)` / `(Max)`), each with its own
//! index version score. These helpers keep one identity rule shared by the
//! Settings projection (`tofu-front-host`) and routing's evidence lookup
//! (`tofu-core-rs`):
//!
//! - exact identity matches a canonical Model against one AA row's full
//!   name/slug (never a variant prefix match);
//! - variant identity strips only a trailing, recognized reasoning-effort
//!   label (`(Low)`, `(Medium, Default Fallback)`, `(Xhigh)`, `(Max)`,
//!   `(Persistent)`, `(Non-reasoning)`, `(Reasoning)`, `(Minimal)`) so a
//!   Model can carry its complete depth ladder without cross-family collision;
//! - creator filter mirrors the existing family/brand alias rule.
//!
//! Missing measurements are unknown, never zero; `0` is a valid known score.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::Value;

use crate::creator_identity::FAMILY_BRAND_KEYS;

/// The AA enrichment cache is authored under a 24-hour public-dataset budget.
/// Routing may not rank on a score older than that.
pub const AA_CACHE_TTL_SECS: f64 = 24.0 * 3600.0;
/// On-disk `aa_index/models.json` schema written by the Settings projection.
pub const AA_CACHE_SCHEMA: i64 = 2;

/// Reasoning-effort tokens recognized in a row's trailing parenthetical.
/// The returned spelling is the canonical lower-case effort key.
const EFFORT_TOKENS: &[(&str, &str)] = &[
    ("non-reasoning", "non_reasoning"),
    ("non_reasoning", "non_reasoning"),
    ("nonreasoning", "non_reasoning"),
    ("minimal", "minimal"),
    ("low", "low"),
    ("medium", "medium"),
    ("high", "high"),
    ("xhigh", "xhigh"),
    ("x-high", "xhigh"),
    ("extra-high", "xhigh"),
    ("max", "max"),
    ("persistent", "persistent"),
    ("reasoning", "reasoning"),
];

const EFFORT_ORDER: &[&str] = &[
    "non_reasoning",
    "reasoning",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];

fn as_trimmed_str(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).map(str::trim).unwrap_or("")
}

/// Normalize identity text to lowercase ASCII alphanumerics.
pub fn normalize_alnum(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Normalized key set for a group of identifier strings (empty values drop).
pub fn normalized_keys(parts: &[&str]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for part in parts {
        let normalized = normalize_alnum(part);
        if !normalized.is_empty() {
            keys.insert(normalized);
        }
    }
    keys
}

/// Extract the trailing parenthesized group of a display name, if any.
fn trailing_parenthetical(name: &str) -> Option<(&str, &str)> {
    let trimmed = name.trim();
    let close = trimmed.strip_suffix(')')?;
    let open = close.rfind('(')?;
    Some((&close[..open], &close[open + 1..]))
}

/// Parse the reasoning-effort label carried by an AA row's trailing
/// parenthetical. Extra non-effort qualifiers (for example `Default Fallback`)
/// are allowed; unrelated parentheticals (`Jan '25`, `Preview`, `Daybreak
/// Blue`) return `None` so they never become a variant of another row.
pub fn effort_from_name(name: &str) -> Option<&'static str> {
    let (_, raw) = trailing_parenthetical(name)?;
    let mut found: Option<&'static str> = None;
    for part in raw.split(',') {
        let token = part.trim().to_ascii_lowercase();
        if token.is_empty() || token == "default fallback" {
            continue;
        }
        let matched = EFFORT_TOKENS
            .iter()
            .find(|(needle, _)| *needle == token)
            .map(|(_, canonical)| *canonical)?;
        match found {
            None => found = Some(matched),
            Some(existing) if existing == matched => {}
            Some(_) => return None,
        }
    }
    found
}

/// Deterministic ordering for depth variants (low → high → max → persistent).
pub fn effort_rank(effort: Option<&str>) -> u8 {
    match effort {
        Some(label) => {
            let lowered = label.to_ascii_lowercase();
            EFFORT_ORDER
                .iter()
                .position(|known| *known == lowered)
                .map_or(EFFORT_ORDER.len() as u8, |idx| idx as u8)
        }
        None => EFFORT_ORDER.len() as u8 + 1,
    }
}

/// Display name with a recognized trailing effort parenthetical removed.
pub fn base_name(name: &str) -> String {
    let trimmed = name.trim();
    match trailing_parenthetical(trimmed) {
        Some((prefix, _)) if effort_from_name(trimmed).is_some() => prefix.trim().to_owned(),
        _ => trimmed.to_owned(),
    }
}

fn effort_slug_suffix(effort: &str) -> Option<&'static str> {
    match effort {
        "non_reasoning" => Some("-non-reasoning"),
        "reasoning" => Some("-reasoning"),
        "minimal" => Some("-minimal"),
        "low" => Some("-low"),
        "medium" => Some("-medium"),
        "high" => Some("-high"),
        "xhigh" => Some("-xhigh"),
        "max" => Some("-max"),
        "persistent" => Some("-persistent"),
        _ => None,
    }
}

/// Slug with a recognized trailing effort suffix removed. The base AA row's
/// slug is already unsuffixed (for example `gpt-6-3-26-3-astra` names the
/// `(Max)` row), so it stays unchanged.
pub fn base_slug(slug: &str, effort: Option<&str>) -> String {
    let trimmed = slug.trim();
    let Some(effort) = effort else {
        return trimmed.to_owned();
    };
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(suffix) = effort_slug_suffix(effort) {
        if lowered.ends_with(suffix) {
            return trimmed[..trimmed.len() - suffix.len()].to_owned();
        }
    }
    if effort == "non_reasoning" && lowered.ends_with("-nonreasoning") {
        return trimmed[..trimmed.len() - "-nonreasoning".len()].to_owned();
    }
    trimmed.to_owned()
}

/// Full identity keys (name + slug) of one AA row.
pub fn row_full_keys(row: &Value) -> BTreeSet<String> {
    let name = as_trimmed_str(row.get("aa_name"));
    let slug = as_trimmed_str(row.get("aa_slug"));
    normalized_keys(&[name, slug])
}

/// Base identity keys of one AA row, after stripping a recognized reasoning
/// effort suffix/parenthetical. Non-variant rows keep their full keys.
pub fn row_base_keys(row: &Value) -> BTreeSet<String> {
    let name = as_trimmed_str(row.get("aa_name"));
    let slug = as_trimmed_str(row.get("aa_slug"));
    let effort = effort_from_name(name);
    let base_name = base_name(name);
    let base_slug = base_slug(slug, effort);
    normalized_keys(&[&base_name, &base_slug])
}

/// Creator identity aliases for a normalized creator identifier.
pub fn creator_identities(creator: &str) -> HashSet<String> {
    let normalized = normalize_alnum(creator);
    let mut identities = HashSet::new();
    if normalized.is_empty() {
        return identities;
    }
    identities.insert(normalized.clone());
    for &(family, brands) in FAMILY_BRAND_KEYS {
        let mut keys = HashSet::new();
        let family_key = normalize_alnum(family);
        if !family_key.is_empty() {
            keys.insert(family_key);
        }
        for brand in brands {
            let brand_key = normalize_alnum(brand);
            if !brand_key.is_empty() {
                keys.insert(brand_key);
            }
        }
        if keys.contains(&normalized) {
            identities.extend(keys);
        }
    }
    identities
}

/// Creator keys of one AA row (normalized `aa_creator`).
pub fn row_creator_keys(row: &Value) -> Vec<String> {
    let creator = as_trimmed_str(row.get("aa_creator"));
    let normalized = normalize_alnum(creator);
    if normalized.is_empty() {
        Vec::new()
    } else {
        vec![normalized]
    }
}

fn creator_matches(identities: &HashSet<String>, row_creators: &[String]) -> bool {
    if identities.is_empty() || row_creators.is_empty() {
        return true;
    }
    row_creators.iter().any(|row_key| {
        identities.iter().any(|id| {
            row_key == id || row_key.starts_with(id.as_str()) || id.starts_with(row_key.as_str())
        })
    })
}

/// Identity names of a canonical Model: model_id, display_name and the
/// provider-namespaced leaf.
pub fn model_identity_names(model: &Value) -> HashSet<String> {
    let model_id = as_trimmed_str(model.get("model_id"));
    let display_name = as_trimmed_str(model.get("display_name"));
    let mut names = HashSet::new();
    let mid = normalize_alnum(model_id);
    if !mid.is_empty() {
        names.insert(mid);
    }
    let display = normalize_alnum(display_name);
    if !display.is_empty() {
        names.insert(display);
    }
    if let Some((_, leaf)) = model_id.rsplit_once('/') {
        let leaf_key = normalize_alnum(leaf);
        if !leaf_key.is_empty() {
            names.insert(leaf_key);
        }
    }
    names
}

/// Pre-indexed AA rows for O(1)-ish exact and variant lookups across a whole
/// catalog projection.
#[derive(Default)]
pub struct AaDatasetIndex {
    full_keys: BTreeMap<String, Vec<usize>>,
    base_keys: BTreeMap<String, Vec<usize>>,
    creator_keys: Vec<Vec<String>>,
    any_creator_keys: bool,
}

impl AaDatasetIndex {
    pub fn build(rows: &[Value]) -> Self {
        let mut full_keys: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut base_keys: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut creator_keys = Vec::with_capacity(rows.len());
        let mut any_creator_keys = false;
        for (idx, row) in rows.iter().enumerate() {
            for key in row_full_keys(row) {
                full_keys.entry(key).or_default().push(idx);
            }
            for key in row_base_keys(row) {
                base_keys.entry(key).or_default().push(idx);
            }
            let creators = row_creator_keys(row);
            any_creator_keys |= !creators.is_empty();
            creator_keys.push(creators);
        }
        Self {
            full_keys,
            base_keys,
            creator_keys,
            any_creator_keys,
        }
    }

    fn row_allowed(&self, idx: usize, identities: &HashSet<String>) -> bool {
        if identities.is_empty() || !self.any_creator_keys {
            return true;
        }
        creator_matches(identities, &self.creator_keys[idx])
    }

    /// Exact identity match (full name/slug only). Ambiguous matches return
    /// `None`, matching the published enrichment contract.
    pub fn match_exact(&self, model: &Value) -> Option<usize> {
        let names = model_identity_names(model);
        if names.is_empty() {
            return None;
        }
        let identities = creator_identities(as_trimmed_str(model.get("creator_id")));
        let mut matched: Option<usize> = None;
        for name in &names {
            let Some(indices) = self.full_keys.get(name) else {
                continue;
            };
            for &idx in indices {
                if !self.row_allowed(idx, &identities) {
                    continue;
                }
                if matched.is_some() {
                    return None;
                }
                matched = Some(idx);
            }
        }
        matched
    }

    /// All rows of one model's reasoning-effort ladder (including the base
    /// row), sorted from lowest to highest effort.
    pub fn match_variants(&self, rows: &[Value], model: &Value) -> Vec<usize> {
        let names = model_identity_names(model);
        if names.is_empty() {
            return Vec::new();
        }
        let identities = creator_identities(as_trimmed_str(model.get("creator_id")));
        let mut indices: BTreeSet<usize> = BTreeSet::new();
        for name in &names {
            let Some(candidates) = self.base_keys.get(name) else {
                continue;
            };
            for &idx in candidates {
                if self.row_allowed(idx, &identities) {
                    indices.insert(idx);
                }
            }
        }
        let mut ordered: Vec<usize> = indices.into_iter().collect();
        ordered.sort_by(|&a, &b| {
            let row_a = rows.get(a);
            let row_b = rows.get(b);
            let effort_a =
                row_a.and_then(|row| effort_from_name(as_trimmed_str(row.get("aa_name"))));
            let effort_b =
                row_b.and_then(|row| effort_from_name(as_trimmed_str(row.get("aa_name"))));
            effort_rank(effort_a)
                .cmp(&effort_rank(effort_b))
                .then_with(|| {
                    as_trimmed_str(row_a.and_then(|r| r.get("aa_slug")))
                        .cmp(as_trimmed_str(row_b.and_then(|r| r.get("aa_slug"))))
                })
        });
        ordered
    }

    /// Exact fresh AA Intelligence score for routing evidence. Stale,
    /// ambiguous, creator-mismatched or missing rows return `None`; a known
    /// zero is preserved.
    pub fn exact_intelligence(
        &self,
        rows: &[Value],
        fetched_at: f64,
        now_secs: f64,
        creator_id: &str,
        model_id: &str,
        display_name: Option<&str>,
    ) -> Option<f64> {
        if !fetched_at.is_finite() || !now_secs.is_finite() {
            return None;
        }
        let age = now_secs - fetched_at;
        if age.is_nan() || age > AA_CACHE_TTL_SECS {
            return None;
        }
        let model = serde_json::json!({
            "creator_id": creator_id,
            "model_id": model_id,
            "display_name": display_name.unwrap_or(""),
        });
        let idx = self.match_exact(&model)?;
        let value = rows.get(idx)?.get("intelligence")?.as_f64()?;
        (value.is_finite() && value >= 0.0).then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(name: &str, slug: &str, creator: &str, intelligence: Option<f64>) -> Value {
        json!({
            "aa_name": name,
            "aa_slug": slug,
            "aa_creator": creator,
            "intelligence": intelligence,
        })
    }

    #[test]
    fn effort_parsing_is_strict_about_the_trailing_parenthetical() {
        assert_eq!(effort_from_name("GPT-6.3 Astra (Max)"), Some("max"));
        assert_eq!(effort_from_name("GPT-6.3 Astra (Low)"), Some("low"));
        assert_eq!(
            effort_from_name("Claude Sonnet 5.5 (Medium, Default Fallback)"),
            Some("medium")
        );
        assert_eq!(effort_from_name("Gemini 4 Carbon (Xhigh)"), Some("xhigh"));
        assert_eq!(
            effort_from_name("GPT-6.3 Astra (Persistent)"),
            Some("persistent")
        );
        assert_eq!(
            effort_from_name("DeepSeek V4.1 Flash 1017 (Non-reasoning)"),
            Some("non_reasoning")
        );
        assert_eq!(
            effort_from_name("DeepSeek V3.1 Terminus (Reasoning)"),
            Some("reasoning")
        );
        assert_eq!(effort_from_name("Gemini 2.5 Pro Preview (May' 25)"), None);
        assert_eq!(
            effort_from_name("Solar Pro 2 (Preview) (Non-reasoning)"),
            Some("non_reasoning")
        );
        assert_eq!(effort_from_name("GPT-6 Sol (Daybreak Blue, max)"), None);
        assert_eq!(effort_from_name("Ling-1T"), None);
    }

    #[test]
    fn base_identity_groups_depth_variants_without_crossing_families() {
        assert_eq!(base_name("GPT-6.3 Astra (Max)"), "GPT-6.3 Astra");
        assert_eq!(base_slug("gpt-6-3-astra", Some("max")), "gpt-6-3-astra");
        assert_eq!(base_slug("gpt-6-3-astra-low", Some("low")), "gpt-6-3-astra");
        assert_eq!(
            base_slug(
                "deepseek-v4-1-flash-1017-non-reasoning",
                Some("non_reasoning")
            ),
            "deepseek-v4-1-flash-1017"
        );
        let rows = vec![
            row("GPT-6.3 Astra (Max)", "gpt-6-3-astra", "OpenAI", Some(64.0)),
            row(
                "GPT-6.3 Astra (Low)",
                "gpt-6-3-astra-low",
                "OpenAI",
                Some(43.0),
            ),
            row(
                "GPT-6.3 Astra (Medium)",
                "gpt-6-3-astra-medium",
                "OpenAI",
                Some(57.0),
            ),
            row(
                "GPT-6.3 Astra (High)",
                "gpt-6-3-astra-high",
                "OpenAI",
                Some(61.0),
            ),
            row(
                "GPT-6.3 Astra (Xhigh)",
                "gpt-6-3-astra-xhigh",
                "OpenAI",
                Some(62.0),
            ),
            row(
                "GPT-6.3 Astra (Persistent)",
                "gpt-6-3-astra-persistent",
                "OpenAI",
                Some(63.0),
            ),
            row("GPT-6 Astra (Max)", "gpt-6-astra", "OpenAI", Some(57.0)),
        ];
        let index = AaDatasetIndex::build(&rows);
        let model = json!({
            "creator_id": "openai",
            "model_id": "gpt-6.3-astra",
            "display_name": "GPT-6.3 Astra",
        });
        let exact = index.match_exact(&model).expect("base row");
        assert_eq!(rows[exact]["aa_slug"], json!("gpt-6-3-astra"));
        let variants = index.match_variants(&rows, &model);
        let slugs: Vec<&str> = variants
            .iter()
            .map(|&i| rows[i]["aa_slug"].as_str().unwrap())
            .collect();
        assert_eq!(
            slugs,
            vec![
                "gpt-6-3-astra-low",
                "gpt-6-3-astra-medium",
                "gpt-6-3-astra-high",
                "gpt-6-3-astra-xhigh",
                "gpt-6-3-astra",
                "gpt-6-3-astra-persistent",
            ]
        );
        // Exact match must not accept a variant-prefix row for a different
        // model (`gpt-6` must not inherit `gpt-6.3`).
        let other = json!({
            "creator_id": "openai",
            "model_id": "gpt-6",
            "display_name": "GPT-6",
        });
        assert!(index.match_exact(&other).is_none());
        assert!(index.match_variants(&rows, &other).is_empty());
    }

    #[test]
    fn creator_filter_keeps_same_logical_id_from_another_creator_unmatched() {
        let rows = vec![
            row("Ling-1T", "ling-1t", "InclusionAI", Some(66.0)),
            row("Ling-1T (High)", "ling-1t-high", "InclusionAI", Some(60.0)),
        ];
        let index = AaDatasetIndex::build(&rows);
        let meta = json!({
            "creator_id": "meta",
            "model_id": "Ling-1T",
            "display_name": "Ling-1T"
        });
        assert!(index.match_exact(&meta).is_none());
        let bailing = json!({
            "creator_id": "bailing",
            "model_id": "Ling-1T",
            "display_name": "Ling-1T"
        });
        assert_eq!(index.match_exact(&bailing), Some(0));
    }

    #[test]
    fn fresh_exact_intelligence_keeps_zero_and_rejects_stale_evidence() {
        let rows = vec![
            row("GPT-6.3 Astra (Max)", "gpt-6-3-astra", "OpenAI", Some(61.0)),
            row("Zero Model", "zero-model", "OpenAI", Some(0.0)),
        ];
        let index = AaDatasetIndex::build(&rows);
        let fetched = 1_000.0;
        assert_eq!(
            index.exact_intelligence(
                &rows,
                fetched,
                fetched + 3600.0,
                "openai",
                "gpt-6.3-astra",
                None
            ),
            Some(61.0)
        );
        assert_eq!(
            index.exact_intelligence(
                &rows,
                fetched,
                fetched + 3600.0,
                "openai",
                "zero-model",
                None
            ),
            Some(0.0)
        );
        assert_eq!(
            index.exact_intelligence(
                &rows,
                fetched,
                fetched + AA_CACHE_TTL_SECS + 1.0,
                "openai",
                "gpt-6.3-astra",
                None
            ),
            None
        );
        assert_eq!(
            index.exact_intelligence(&rows, fetched, fetched, "google", "gpt-6.3-astra", None),
            None
        );
    }
}
