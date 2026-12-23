//! Signed cloud model catalog bundle (`tofu.model-catalog-bundle/v1`)
//! canonicalization, Ed25519 signing/verification, and crash-consistent
//! atomic local overlay persistence.
//!
//! Reuses `self_update::{ReleaseSigningKeypair, TrustedReleaseKeys}` and the
//! shared trust root (`contracts/release_signing_public_v1.json`) extended by
//! `TOFU_RELEASE_PUBLIC_KEYS` and `TOFU_MODEL_CATALOG_PUBLIC_KEYS`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

use crate::json_store::read_regular_nofollow_bounded;
use crate::self_update::{
    parse_semver, ReleaseError, ReleaseSignature, ReleaseSigningKeypair, TrustedReleaseKeys,
};

pub const MODEL_CATALOG_BUNDLE_SCHEMA: &str = "tofu.model-catalog-bundle/v1";
pub const MODEL_CATALOG_SIGNATURE_FORMAT: &str = "tofu.catalog-signature/v1";
pub const SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION: u32 = 1;
pub const MODEL_CATALOG_SIGNATURE_DOMAIN: &[u8] = b"tofu.model-catalog-bundle.v1\n";
const APP_VERSION_FILE: &str = include_str!("../../../VERSION");

pub const OVERLAY_FILENAME: &str = "model_catalog_overlay.json";
pub const OVERLAY_META_FILENAME: &str = "model_catalog_overlay_meta.json";

/// Canonical application version compiled into this binary (`VERSION`).
pub fn current_app_version() -> &'static str {
    APP_VERSION_FILE.trim()
}

/// Compare two `catalog_version` strings (`YYYY.MM.DD.N` or `X.Y.Z[-pre]`)
/// numerically. Final releases sort newer than pre-releases sharing the same
/// numeric core (`2026.12.24.1 > 2026.12.24.1-rc.1`).
pub fn compare_catalog_versions(a: &str, b: &str) -> Ordering {
    fn parse_parts(raw: &str) -> ([u64; 4], Option<&str>) {
        let trimmed = raw.trim();
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p)),
            _ => (trimmed, None),
        };
        let mut nums = [0u64; 4];
        for (idx, seg) in core.split('.').take(4).enumerate() {
            nums[idx] = seg.parse::<u64>().unwrap_or(0);
        }
        (nums, pre)
    }

    let (a_nums, a_pre) = parse_parts(a);
    let (b_nums, b_pre) = parse_parts(b);
    match a_nums.cmp(&b_nums) {
        Ordering::Equal => match (a_pre, b_pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(ap), Some(bp)) => ap.cmp(bp),
        },
        other => other,
    }
}

/// Check whether an item declaring an optional `min_app_version` can safely
/// load on `current_app_version`. Unparseable future specs fail closed (`false`).
pub fn is_app_version_compatible(min_app_version: Option<&str>, current_app: Option<&str>) -> bool {
    let Some(required) = min_app_version.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(current) = current_app.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    match (parse_semver(current), parse_semver(required)) {
        (Some(cur), Some(req)) => cur >= req,
        _ => false,
    }
}

/// Returns `true` when a persisted local overlay was installed under an older
/// ToFu binary AND its `catalog_version` is strictly older than this upgraded
/// binary's compiled-in catalog baseline, preventing binary upgrades from being
/// downgraded by stale cached overlays.
pub fn is_persisted_overlay_superseded_by_upgrade(
    meta: &CatalogOverlayMeta,
    overlay_catalog_version: &str,
    current_app: &str,
    builtin_catalog_version: &str,
) -> bool {
    let Some(installed_app) = meta
        .installed_on_app_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let (Some(cur_semver), Some(prev_semver)) =
        (parse_semver(current_app), parse_semver(installed_app))
    else {
        return false;
    };
    cur_semver > prev_semver
        && !builtin_catalog_version.trim().is_empty()
        && compare_catalog_versions(overlay_catalog_version, builtin_catalog_version)
            == Ordering::Less
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogBundleError {
    Io(String),
    InvalidBundle(String),
    UnsupportedSchemaVersion { required: u64, supported: u32 },
    MissingSignature,
    InvalidSignature(String),
    UntrustedKey(String),
}

impl fmt::Display for CatalogBundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "model catalog I/O error: {msg}"),
            Self::InvalidBundle(msg) => write!(f, "invalid model catalog bundle: {msg}"),
            Self::UnsupportedSchemaVersion {
                required,
                supported,
            } => write!(
                f,
                "model catalog bundle requires schema version {required}, but this server supports up to {supported}"
            ),
            Self::MissingSignature => {
                write!(f, "model catalog bundle is missing required Ed25519 signature")
            }
            Self::InvalidSignature(msg) => write!(f, "model catalog signature invalid: {msg}"),
            Self::UntrustedKey(msg) => write!(f, "model catalog signing key untrusted: {msg}"),
        }
    }
}

impl std::error::Error for CatalogBundleError {}

impl From<ReleaseError> for CatalogBundleError {
    fn from(err: ReleaseError) -> Self {
        match err {
            ReleaseError::Io(msg) => Self::Io(msg),
            ReleaseError::UntrustedKey(msg) => Self::UntrustedKey(msg),
            ReleaseError::InvalidSignature(msg) => Self::InvalidSignature(msg),
            other => Self::InvalidBundle(other.to_string()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct VerifiedCatalogBundle {
    pub raw_value: Value,
    pub catalog_version: String,
    pub published_at: String,
    pub min_schema_version: u32,
    pub verified_key_id: String,
    pub bundle_sha256: String,
    pub model_count: usize,
    pub pricing_count: usize,
    pub provider_template_count: usize,
    pub mcp_catalog_count: usize,
    pub skills_catalog_count: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogOverlayMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_feed_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_on_app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Recursively sort every JSON object's keys so signing bytes are canonical and
/// order-independent across serializers.
fn sort_json_recursive(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), sort_json_recursive(v)))
                .collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_recursive).collect()),
        other => other.clone(),
    }
}

/// Canonical unsigned payload bytes of a catalog bundle (with top-level
/// `"signature"` removed and all nested object keys sorted deterministically).
pub fn canonical_bundle_signing_bytes(bundle: &Value) -> Result<Vec<u8>, CatalogBundleError> {
    let Some(obj) = bundle.as_object() else {
        return Err(CatalogBundleError::InvalidBundle(
            "bundle root must be a JSON object".into(),
        ));
    };
    let mut unsigned = obj.clone();
    unsigned.remove("signature");
    let canonical = sort_json_recursive(&Value::Object(unsigned));
    serde_json::to_vec(&canonical)
        .map_err(|e| CatalogBundleError::InvalidBundle(format!("canonical serialize failed: {e}")))
}

fn is_valid_catalog_version(version: &str) -> bool {
    let trimmed = version.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    let core = trimmed.split('-').next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    if !(3..=4).contains(&parts.len()) {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Validate structural and schema invariants of a catalog bundle object.
pub fn validate_bundle_structure(
    bundle: &Value,
) -> Result<(String, String, u32, usize, usize), CatalogBundleError> {
    let Some(obj) = bundle.as_object() else {
        return Err(CatalogBundleError::InvalidBundle(
            "bundle root must be a JSON object".into(),
        ));
    };
    let contract_version = obj
        .get("contract_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if contract_version != MODEL_CATALOG_BUNDLE_SCHEMA {
        return Err(CatalogBundleError::InvalidBundle(format!(
            "unsupported contract_version {contract_version:?} (expected {MODEL_CATALOG_BUNDLE_SCHEMA:?})"
        )));
    }
    let catalog_version = obj
        .get("catalog_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !is_valid_catalog_version(catalog_version) {
        return Err(CatalogBundleError::InvalidBundle(format!(
            "invalid catalog_version {catalog_version:?}"
        )));
    }
    let published_at = obj
        .get("published_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if published_at.len() < 10 || published_at.len() > 64 {
        return Err(CatalogBundleError::InvalidBundle(
            "published_at must be an ISO-8601 / RFC 3339 timestamp".into(),
        ));
    }
    let Some(min_schema) = obj.get("min_schema_version").and_then(Value::as_u64) else {
        return Err(CatalogBundleError::InvalidBundle(
            "min_schema_version must be a positive integer".into(),
        ));
    };
    if min_schema == 0 {
        return Err(CatalogBundleError::InvalidBundle(
            "min_schema_version must be >= 1".into(),
        ));
    }
    if min_schema > u64::from(SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION) {
        return Err(CatalogBundleError::UnsupportedSchemaVersion {
            required: min_schema,
            supported: SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
        });
    }
    let creators = obj
        .get("creators")
        .and_then(Value::as_array)
        .ok_or_else(|| CatalogBundleError::InvalidBundle("creators must be an array".into()))?;
    for (idx, creator) in creators.iter().enumerate() {
        let Some(cobj) = creator.as_object() else {
            return Err(CatalogBundleError::InvalidBundle(format!(
                "creators[{idx}] must be an object"
            )));
        };
        if cobj
            .get("creator_id")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
            || cobj
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err(CatalogBundleError::InvalidBundle(format!(
                "creators[{idx}] requires non-empty creator_id and name"
            )));
        }
    }
    let models = obj
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| CatalogBundleError::InvalidBundle("models must be an array".into()))?;
    for (idx, model) in models.iter().enumerate() {
        let Some(mobj) = model.as_object() else {
            return Err(CatalogBundleError::InvalidBundle(format!(
                "models[{idx}] must be an object"
            )));
        };
        if mobj
            .get("creator_id")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
            || mobj
                .get("model_id")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            || mobj
                .get("display_name")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err(CatalogBundleError::InvalidBundle(format!(
                "models[{idx}] requires non-empty creator_id, model_id, display_name"
            )));
        }
        if mobj.get("capabilities").and_then(Value::as_array).is_none() {
            return Err(CatalogBundleError::InvalidBundle(format!(
                "models[{idx}].capabilities must be an array"
            )));
        }
        if mobj
            .get("context_window")
            .and_then(Value::as_i64)
            .is_none_or(|v| v < 1)
        {
            return Err(CatalogBundleError::InvalidBundle(format!(
                "models[{idx}].context_window must be a positive integer"
            )));
        }
    }
    if let Some(providers) = obj.get("providers") {
        if !providers.is_array() {
            return Err(CatalogBundleError::InvalidBundle(
                "providers must be an array".into(),
            ));
        }
    }
    if let Some(templates) = obj.get("provider_templates") {
        let Some(arr) = templates.as_array() else {
            return Err(CatalogBundleError::InvalidBundle(
                "provider_templates must be an array".into(),
            ));
        };
        for (idx, tpl) in arr.iter().enumerate() {
            let Some(tobj) = tpl.as_object() else {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "provider_templates[{idx}] must be an object"
                )));
            };
            if tobj
                .get("key")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
                || tobj
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
            {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "provider_templates[{idx}] requires non-empty key and name"
                )));
            }
        }
    }
    for (field, label) in [
        ("retired_template_keys", "retired_template_keys"),
        ("retired_mcp_ids", "retired_mcp_ids"),
        ("retired_skill_ids", "retired_skill_ids"),
    ] {
        if let Some(arr_val) = obj.get(field) {
            let Some(arr) = arr_val.as_array() else {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "{label} must be an array"
                )));
            };
            for (idx, item) in arr.iter().enumerate() {
                if item
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.len() > 256)
                {
                    return Err(CatalogBundleError::InvalidBundle(format!(
                        "{label}[{idx}] must be a non-empty identifier string"
                    )));
                }
            }
        }
    }
    for field in ["mcp_catalog", "skills_catalog"] {
        if let Some(arr_val) = obj.get(field) {
            let Some(arr) = arr_val.as_array() else {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "{field} must be an array"
                )));
            };
            for (idx, entry) in arr.iter().enumerate() {
                let Some(eobj) = entry.as_object() else {
                    return Err(CatalogBundleError::InvalidBundle(format!(
                        "{field}[{idx}] must be an object"
                    )));
                };
                if eobj
                    .get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err(CatalogBundleError::InvalidBundle(format!(
                        "{field}[{idx}] requires non-empty id"
                    )));
                }
            }
        }
    }
    let pricing_count = if let Some(pt) = obj.get("pricing_tables") {
        let Some(pt_obj) = pt.as_object() else {
            return Err(CatalogBundleError::InvalidBundle(
                "pricing_tables must be an object".into(),
            ));
        };
        pt_obj
            .get("model_pricing")
            .and_then(Value::as_object)
            .map_or(0, Map::len)
    } else {
        0
    };
    if let Some(wm) = obj.get("wire_mappings") {
        let Some(wm_obj) = wm.as_object() else {
            return Err(CatalogBundleError::InvalidBundle(
                "wire_mappings must be an object".into(),
            ));
        };
        for (wire, target) in wm_obj {
            let Some(tobj) = target.as_object() else {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "wire_mappings[{wire:?}] must be an object"
                )));
            };
            if tobj
                .get("creator_id")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
                || tobj
                    .get("model_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
            {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "wire_mappings[{wire:?}] requires creator_id and model_id"
                )));
            }
        }
    }
    if let Some(aliases) = obj.get("deprecated_aliases") {
        let Some(aobj) = aliases.as_object() else {
            return Err(CatalogBundleError::InvalidBundle(
                "deprecated_aliases must be an object".into(),
            ));
        };
        for (alias, target) in aobj {
            let Some(tobj) = target.as_object() else {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "deprecated_aliases[{alias:?}] must be an object"
                )));
            };
            if tobj
                .get("creator_id")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
                || tobj
                    .get("model_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
            {
                return Err(CatalogBundleError::InvalidBundle(format!(
                    "deprecated_aliases[{alias:?}] requires creator_id and model_id"
                )));
            }
        }
    }
    Ok((
        catalog_version.to_owned(),
        published_at.to_owned(),
        min_schema as u32,
        models.len(),
        pricing_count,
    ))
}

/// Sign a catalog bundle JSON value in-place, embedding the Ed25519 signature
/// envelope under top-level `"signature"`.
pub fn sign_bundle_value(
    bundle: &mut Value,
    keypair: &ReleaseSigningKeypair,
) -> Result<ReleaseSignature, CatalogBundleError> {
    validate_bundle_structure(bundle)?;
    let signing_bytes = canonical_bundle_signing_bytes(bundle)?;
    let sig = keypair.sign_domain_bytes(
        MODEL_CATALOG_SIGNATURE_DOMAIN,
        &signing_bytes,
        MODEL_CATALOG_SIGNATURE_FORMAT,
    );
    let sig_val = serde_json::to_value(&sig)
        .map_err(|e| CatalogBundleError::InvalidBundle(format!("serialize signature: {e}")))?;
    if let Some(obj) = bundle.as_object_mut() {
        obj.insert("signature".to_owned(), sig_val);
    }
    Ok(sig)
}

/// Load the trusted Ed25519 public key registry for model catalog bundles:
/// built-in `contracts/release_signing_public_v1.json` plus any keys in
/// `TOFU_RELEASE_PUBLIC_KEYS` and `TOFU_MODEL_CATALOG_PUBLIC_KEYS`.
/// Each env var may contain comma-separated 64-hex Ed25519 public keys OR a
/// path to a public-key registry JSON file (such as produced by
/// `tofu catalog-bundle keygen --public <file>`).
pub fn load_trusted_catalog_keys(
    explicit_file: Option<&Path>,
) -> Result<TrustedReleaseKeys, CatalogBundleError> {
    let mut combined_hex = Vec::new();
    let mut resolved_file: Option<PathBuf> = explicit_file.map(Path::to_path_buf);
    for env_key in ["TOFU_RELEASE_PUBLIC_KEYS", "TOFU_MODEL_CATALOG_PUBLIC_KEYS"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                continue;
            }
            let as_path = Path::new(trimmed);
            if as_path.is_file() {
                if resolved_file.is_none() {
                    resolved_file = Some(as_path.to_path_buf());
                } else {
                    // Extract public_hex entries from additional public-key JSON files.
                    let raw = read_regular_nofollow_bounded(as_path, MAX_FRAME_BODY_BYTES)
                        .map_err(|e| {
                            CatalogBundleError::Io(format!("{}: {e}", as_path.display()))
                        })?;
                    let parsed: Value = serde_json::from_slice(&raw).map_err(|e| {
                        CatalogBundleError::InvalidBundle(format!("{}: {e}", as_path.display()))
                    })?;
                    if let Some(arr) = parsed.get("keys").and_then(Value::as_array) {
                        for item in arr {
                            if item.get("status").and_then(Value::as_str) != Some("revoked") {
                                if let Some(hex) = item.get("public_hex").and_then(Value::as_str) {
                                    combined_hex.push(hex.trim().to_owned());
                                }
                            }
                        }
                    }
                }
            } else {
                combined_hex.push(trimmed.to_owned());
            }
        }
    }
    let env_joined = (!combined_hex.is_empty()).then(|| combined_hex.join(","));
    TrustedReleaseKeys::load_with_overrides(resolved_file.as_deref(), env_joined.as_deref())
        .map_err(Into::into)
}

/// Parse, validate, and fail-closed Ed25519-verify raw catalog bundle JSON bytes.
/// Accepts either an embedded `"signature"` field or an explicit detached
/// `detached_sig_bytes` JSON envelope. Rejects unsigned or tampered bundles.
pub fn verify_bundle_bytes(
    raw: &[u8],
    detached_sig_bytes: Option<&[u8]>,
    trusted: &TrustedReleaseKeys,
) -> Result<VerifiedCatalogBundle, CatalogBundleError> {
    let value: Value = serde_json::from_slice(raw)
        .map_err(|e| CatalogBundleError::InvalidBundle(format!("malformed JSON: {e}")))?;
    let (catalog_version, published_at, min_schema_version, model_count, pricing_count) =
        validate_bundle_structure(&value)?;

    let sig_doc: ReleaseSignature = if let Some(inline) = value.get("signature") {
        serde_json::from_value(inline.clone()).map_err(|e| {
            CatalogBundleError::InvalidSignature(format!("malformed inline signature: {e}"))
        })?
    } else if let Some(detached) = detached_sig_bytes {
        serde_json::from_slice(detached).map_err(|e| {
            CatalogBundleError::InvalidSignature(format!("malformed detached signature: {e}"))
        })?
    } else {
        return Err(CatalogBundleError::MissingSignature);
    };

    let signing_bytes = canonical_bundle_signing_bytes(&value)?;
    let verified_key_id = trusted.verify_domain_signature(
        MODEL_CATALOG_SIGNATURE_DOMAIN,
        &signing_bytes,
        MODEL_CATALOG_SIGNATURE_FORMAT,
        &sig_doc,
    )?;

    let mut hasher = Sha256::new();
    hasher.update(&signing_bytes);
    let bundle_sha256 = hex::encode(hasher.finalize());

    let provider_template_count = value
        .get("provider_templates")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mcp_catalog_count = value
        .get("mcp_catalog")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let skills_catalog_count = value
        .get("skills_catalog")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    Ok(VerifiedCatalogBundle {
        raw_value: value,
        catalog_version,
        published_at,
        min_schema_version,
        verified_key_id,
        bundle_sha256,
        model_count,
        pricing_count,
        provider_template_count,
        mcp_catalog_count,
        skills_catalog_count,
    })
}

pub fn overlay_bundle_path(config_dir: &Path) -> PathBuf {
    config_dir.join(OVERLAY_FILENAME)
}

pub fn overlay_meta_path(config_dir: &Path) -> PathBuf {
    config_dir.join(OVERLAY_META_FILENAME)
}

fn write_bytes_atomic(dest: &Path, bytes: &[u8]) -> Result<(), CatalogBundleError> {
    crate::json_store::write_bytes_atomic_with_mode(dest, bytes, 0o600)
        .map_err(|e| CatalogBundleError::Io(format!("atomic write {}: {e}", dest.display())))
}

/// Atomically persist an already-verified catalog bundle and its metadata sidecar.
pub fn persist_verified_overlay_atomic(
    config_dir: &Path,
    raw_bundle_bytes: &[u8],
    meta: &CatalogOverlayMeta,
) -> Result<(), CatalogBundleError> {
    write_bytes_atomic(&overlay_bundle_path(config_dir), raw_bundle_bytes)?;
    let meta_bytes = serde_json::to_vec_pretty(meta)
        .map_err(|e| CatalogBundleError::Io(format!("serialize overlay meta: {e}")))?;
    write_bytes_atomic(&overlay_meta_path(config_dir), &meta_bytes)?;
    Ok(())
}

/// Atomically update only the overlay metadata sidecar (for example recording
/// `last_error` on an offline fallback while keeping the last verified bundle).
pub fn persist_overlay_meta_atomic(
    config_dir: &Path,
    meta: &CatalogOverlayMeta,
) -> Result<(), CatalogBundleError> {
    let meta_bytes = serde_json::to_vec_pretty(meta)
        .map_err(|e| CatalogBundleError::Io(format!("serialize overlay meta: {e}")))?;
    write_bytes_atomic(&overlay_meta_path(config_dir), &meta_bytes)
}

pub fn load_overlay_meta(config_dir: &Path) -> CatalogOverlayMeta {
    let path = overlay_meta_path(config_dir);
    read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CatalogOverlayMeta>(&bytes).ok())
        .unwrap_or_default()
}

/// Load and fail-closed Ed25519 re-verify a persisted local catalog overlay.
/// Returns `Ok(None)` when no overlay file exists on disk.
pub fn load_and_verify_persisted_overlay(
    config_dir: &Path,
    trusted: &TrustedReleaseKeys,
) -> Result<Option<(VerifiedCatalogBundle, CatalogOverlayMeta)>, CatalogBundleError> {
    let path = overlay_bundle_path(config_dir);
    let raw = match read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CatalogBundleError::Io(format!("{}: {e}", path.display()))),
    };
    let verified = verify_bundle_bytes(&raw, None, trusted)?;
    let meta = load_overlay_meta(config_dir);
    Ok(Some((verified, meta)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn sample_unsigned_bundle() -> Value {
        json!({
            "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
            "catalog_version": "2026.12.15.1",
            "published_at": "2026-12-15T06:00:00Z",
            "min_schema_version": 1,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI", "website": "https://openai.com"}
            ],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "display_name": "GPT-6.3 Astra",
                    "capabilities": ["text", "vision", "audio_chat", "video", "thinking"],
                    "context_window": 1050000,
                    "max_output_tokens": 128000,
                    "quality_rank": 99.0,
                    "lifecycle": "stable",
                    "release_date": "2026-12-11",
                    "list_pricing": {
                        "input": 8.0,
                        "output": 40.0,
                        "cache_read": 0.4,
                        "cache_write": 10.0,
                        "currency": "USD",
                        "unit": "per_million_tokens"
                    }
                }
            ],
            "providers": [],
            "pricing_tables": {
                "model_pricing": {
                    "gpt-6.3-astra": {
                        "input": 8.0,
                        "output": 40.0,
                        "cacheWriteMul": 1.25,
                        "cacheReadMul": 0.05,
                        "name": "GPT-6.3 Astra"
                    }
                }
            },
            "wire_mappings": {
                "openai/gpt-6.3-astra": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}
            },
            "deprecated_aliases": {}
        })
    }

    #[test]
    fn signed_bundle_verifies_and_rejects_tampering_untrusted_keys_and_future_schema() {
        let keypair = ReleaseSigningKeypair::generate().expect("keygen");
        let trusted = TrustedReleaseKeys::from_single_public_bytes(
            keypair.public_key_bytes(),
            "test-catalog-key",
        );

        let mut bundle = sample_unsigned_bundle();
        // Unsigned bundle must fail closed.
        let unsigned_raw = serde_json::to_vec(&bundle).unwrap();
        assert_eq!(
            verify_bundle_bytes(&unsigned_raw, None, &trusted).unwrap_err(),
            CatalogBundleError::MissingSignature
        );

        let sig = sign_bundle_value(&mut bundle, &keypair).expect("sign");
        assert_eq!(sig.format, MODEL_CATALOG_SIGNATURE_FORMAT);
        let signed_raw = serde_json::to_vec_pretty(&bundle).unwrap();

        let verified = verify_bundle_bytes(&signed_raw, None, &trusted).expect("verify ok");
        assert_eq!(verified.catalog_version, "2026.12.15.1");
        assert_eq!(verified.verified_key_id, keypair.key_id());
        assert_eq!(verified.model_count, 1);
        assert_eq!(verified.pricing_count, 1);

        // Tampering any field must fail verification.
        let mut tampered = bundle.clone();
        tampered["models"][0]["list_pricing"]["input"] = json!(0.01);
        let tampered_raw = serde_json::to_vec(&tampered).unwrap();
        assert!(matches!(
            verify_bundle_bytes(&tampered_raw, None, &trusted),
            Err(CatalogBundleError::InvalidSignature(_))
        ));

        // Different untrusted keypair must be rejected fail-closed.
        let other = ReleaseSigningKeypair::generate().expect("other keygen");
        let untrusted =
            TrustedReleaseKeys::from_single_public_bytes(other.public_key_bytes(), "other-key");
        assert!(matches!(
            verify_bundle_bytes(&signed_raw, None, &untrusted),
            Err(CatalogBundleError::UntrustedKey(_))
        ));

        // Future min_schema_version must fail closed before trusting payload.
        let mut future = sample_unsigned_bundle();
        future["min_schema_version"] = json!(99);
        let future_raw = serde_json::to_vec(&future).unwrap();
        assert_eq!(
            verify_bundle_bytes(&future_raw, None, &trusted).unwrap_err(),
            CatalogBundleError::UnsupportedSchemaVersion {
                required: 99,
                supported: SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
            }
        );
    }

    #[test]
    fn atomic_overlay_persistence_roundtrips_and_rejects_on_disk_tampering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let keypair = ReleaseSigningKeypair::generate().expect("keygen");
        let trusted = TrustedReleaseKeys::from_single_public_bytes(
            keypair.public_key_bytes(),
            "test-catalog-key",
        );

        let mut bundle = sample_unsigned_bundle();
        sign_bundle_value(&mut bundle, &keypair).expect("sign");
        let signed_raw = serde_json::to_vec_pretty(&bundle).unwrap();
        let meta = CatalogOverlayMeta {
            catalog_version: Some("2026.12.15.1".into()),
            published_at: Some("2026-12-15T06:00:00Z".into()),
            synced_at: Some(1_797_300_000),
            etag: Some("\"v1\"".into()),
            feed_url: Some("https://example.invalid/catalog.json".into()),
            active_feed_url: Some("https://example.invalid/catalog.json".into()),
            installed_on_app_version: Some(current_app_version().to_owned()),
            verified_key_id: Some(keypair.key_id()),
            bundle_sha256: Some("abc".into()),
            last_error: None,
        };
        persist_verified_overlay_atomic(dir.path(), &signed_raw, &meta).expect("persist");

        let (loaded, loaded_meta) = load_and_verify_persisted_overlay(dir.path(), &trusted)
            .expect("load ok")
            .expect("overlay present");
        assert_eq!(loaded.catalog_version, "2026.12.15.1");
        assert_eq!(loaded_meta.etag.as_deref(), Some("\"v1\""));

        // Corrupting on-disk overlay fails verification on restart.
        let mut bad = bundle.clone();
        bad["catalog_version"] = json!("2026.12.15.99");
        fs::write(
            overlay_bundle_path(dir.path()),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            load_and_verify_persisted_overlay(dir.path(), &trusted),
            Err(CatalogBundleError::InvalidSignature(_))
        ));
    }

    #[test]
    fn overlay_and_trusted_key_reads_enforce_nofollow_bounds_and_not_found() {
        struct EnvRestore {
            release: Option<String>,
            catalog: Option<String>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                match &self.release {
                    Some(v) => std::env::set_var("TOFU_RELEASE_PUBLIC_KEYS", v),
                    None => std::env::remove_var("TOFU_RELEASE_PUBLIC_KEYS"),
                }
                match &self.catalog {
                    Some(v) => std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", v),
                    None => std::env::remove_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS"),
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let keypair = ReleaseSigningKeypair::generate().expect("keygen");
        let trusted = TrustedReleaseKeys::from_single_public_bytes(
            keypair.public_key_bytes(),
            "test-catalog-key",
        );

        // Missing overlay returns Ok(None).
        assert!(load_and_verify_persisted_overlay(dir.path(), &trusted)
            .expect("missing ok")
            .is_none());

        let mut bundle = sample_unsigned_bundle();
        sign_bundle_value(&mut bundle, &keypair).expect("sign");
        let signed_raw = serde_json::to_vec(&bundle).unwrap();
        let meta = CatalogOverlayMeta {
            etag: Some("\"v1\"".into()),
            ..CatalogOverlayMeta::default()
        };
        let meta_raw = serde_json::to_vec(&meta).unwrap();

        let overlay_path = overlay_bundle_path(dir.path());
        let meta_path = overlay_meta_path(dir.path());

        // Oversized overlay and meta are rejected.
        let mut big_overlay = signed_raw.clone();
        big_overlay.resize(MAX_FRAME_BODY_BYTES + 1, b' ');
        fs::write(&overlay_path, &big_overlay).unwrap();
        assert!(matches!(
            load_and_verify_persisted_overlay(dir.path(), &trusted),
            Err(CatalogBundleError::Io(_))
        ));

        let mut big_meta = meta_raw.clone();
        big_meta.resize(MAX_FRAME_BODY_BYTES + 1, b' ');
        fs::write(&meta_path, &big_meta).unwrap();
        assert_eq!(load_overlay_meta(dir.path()), CatalogOverlayMeta::default());

        // Directory at overlay path fails closed as Io (not Ok(None)).
        fs::remove_file(&overlay_path).unwrap();
        fs::create_dir(&overlay_path).unwrap();
        assert!(matches!(
            load_and_verify_persisted_overlay(dir.path(), &trusted),
            Err(CatalogBundleError::Io(_))
        ));
        fs::remove_dir(&overlay_path).unwrap();

        // Additional env key file obeys size bound (line 404).
        let primary_pub = dir.path().join("primary.public.json");
        let secondary_pub = dir.path().join("secondary.public.json");
        let other = ReleaseSigningKeypair::generate().expect("other keygen");
        keypair.save_public_file(&primary_pub).unwrap();
        other.save_public_file(&secondary_pub).unwrap();
        let _guard = EnvRestore {
            release: std::env::var("TOFU_RELEASE_PUBLIC_KEYS").ok(),
            catalog: std::env::var("TOFU_MODEL_CATALOG_PUBLIC_KEYS").ok(),
        };
        std::env::remove_var("TOFU_RELEASE_PUBLIC_KEYS");
        std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", &secondary_pub);
        let both = load_trusted_catalog_keys(Some(&primary_pub)).expect("both keys");
        assert_eq!(both.keys.len(), 2);

        let big_secondary = dir.path().join("big-secondary.public.json");
        let mut padded_sec = fs::read(&secondary_pub).unwrap();
        padded_sec.resize(MAX_FRAME_BODY_BYTES + 1, b' ');
        fs::write(&big_secondary, &padded_sec).unwrap();
        std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", &big_secondary);
        assert!(matches!(
            load_trusted_catalog_keys(Some(&primary_pub)),
            Err(CatalogBundleError::Io(_))
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let real_overlay = dir.path().join("real-overlay.json");
            fs::write(&real_overlay, &signed_raw).unwrap();
            symlink(&real_overlay, &overlay_path).unwrap();
            assert!(matches!(
                load_and_verify_persisted_overlay(dir.path(), &trusted),
                Err(CatalogBundleError::Io(_))
            ));

            let real_meta = dir.path().join("real-meta.json");
            fs::write(&real_meta, &meta_raw).unwrap();
            fs::remove_file(&meta_path).unwrap();
            symlink(&real_meta, &meta_path).unwrap();
            assert_eq!(load_overlay_meta(dir.path()), CatalogOverlayMeta::default());

            let sec_link = dir.path().join("sec-link.public.json");
            symlink(&secondary_pub, &sec_link).unwrap();
            std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", &sec_link);
            assert!(matches!(
                load_trusted_catalog_keys(Some(&primary_pub)),
                Err(CatalogBundleError::Io(_))
            ));

            fs::remove_file(&overlay_path).unwrap();
            crate::json_store::test_make_fifo(&overlay_path);
            let dir_path = dir.path().to_path_buf();
            let trusted_clone = trusted.clone();
            let fifo_res = crate::json_store::test_run_nonblocking(
                &overlay_path,
                "load_and_verify_persisted_overlay",
                move || load_and_verify_persisted_overlay(&dir_path, &trusted_clone).err(),
            );
            assert!(matches!(fifo_res, Some(CatalogBundleError::Io(_))));

            fs::remove_file(&meta_path).unwrap();
            crate::json_store::test_make_fifo(&meta_path);
            let dir_path = dir.path().to_path_buf();
            let fifo_meta = crate::json_store::test_run_nonblocking(
                &meta_path,
                "load_overlay_meta",
                move || load_overlay_meta(&dir_path),
            );
            assert_eq!(fifo_meta, CatalogOverlayMeta::default());
        }
    }

    #[test]
    fn catalog_version_ordering_and_upgrade_anti_rollback_work_precisely() {
        assert_eq!(
            compare_catalog_versions("2026.12.24.1", "2026.12.24.2"),
            Ordering::Less
        );
        assert_eq!(
            compare_catalog_versions("2026.12.24.10", "2026.12.24.2"),
            Ordering::Greater
        );
        assert_eq!(
            compare_catalog_versions("2026.12.24", "2026.12.24.0"),
            Ordering::Equal
        );
        assert_eq!(
            compare_catalog_versions("2026.12.24.1", "2026.12.24.1-beta.1"),
            Ordering::Greater
        );

        assert!(is_app_version_compatible(None, Some("0.19.4")));
        assert!(is_app_version_compatible(Some("0.19.4"), Some("0.19.4")));
        assert!(is_app_version_compatible(Some("0.18.0"), Some("0.19.4")));
        assert!(!is_app_version_compatible(Some("0.20.0"), Some("0.19.4")));
        assert!(!is_app_version_compatible(
            Some("not-semver"),
            Some("0.19.4")
        ));

        let old_meta = CatalogOverlayMeta {
            installed_on_app_version: Some("0.19.3".into()),
            ..CatalogOverlayMeta::default()
        };
        // Upgraded binary (0.19.4 > 0.19.3) with newer builtin floor (2026.12.24.0 > 2026.12.20.1)
        // must shed the stale cached overlay.
        assert!(is_persisted_overlay_superseded_by_upgrade(
            &old_meta,
            "2026.12.20.1",
            "0.19.4",
            "2026.12.24.0"
        ));
        // Newer cloud overlay (2026.12.25.1) survives the binary upgrade.
        assert!(!is_persisted_overlay_superseded_by_upgrade(
            &old_meta,
            "2026.12.25.1",
            "0.19.4",
            "2026.12.24.0"
        ));
        // Overlay installed on the same binary version is never shed as stale.
        let same_meta = CatalogOverlayMeta {
            installed_on_app_version: Some("0.19.4".into()),
            ..CatalogOverlayMeta::default()
        };
        assert!(!is_persisted_overlay_superseded_by_upgrade(
            &same_meta,
            "2026.12.15.1",
            "0.19.4",
            "2026.12.24.0"
        ));
    }

    #[test]
    fn bundle_validates_provider_templates_mcp_and_skills_catalog_sections() {
        let keypair = ReleaseSigningKeypair::generate().expect("keygen");
        let trusted =
            TrustedReleaseKeys::from_single_public_bytes(keypair.public_key_bytes(), "test");

        let mut bundle = sample_unsigned_bundle();
        bundle["provider_templates"] = json!([
            {
                "key": "new_vendor",
                "name": "New Vendor AI",
                "brand": "new_vendor",
                "category": "official",
                "base_url": "https://api.newvendor.example/v1",
                "protocol": "openai",
                "catalog_mode": "curated",
                "offering_recipes": [{"model_id": "nv-1", "capabilities": ["text"]}]
            }
        ]);
        bundle["retired_template_keys"] = json!(["obsolete_vendor"]);
        bundle["mcp_catalog"] = json!([{"id": "new-mcp", "name": "New MCP"}]);
        bundle["retired_mcp_ids"] = json!(["old-mcp"]);
        bundle["skills_catalog"] = json!([{"id": "new-skill", "name": "New Skill"}]);
        bundle["retired_skill_ids"] = json!(["old-skill"]);

        sign_bundle_value(&mut bundle, &keypair).expect("sign");
        let raw = serde_json::to_vec(&bundle).unwrap();
        let verified = verify_bundle_bytes(&raw, None, &trusted).expect("verify");
        assert_eq!(verified.provider_template_count, 1);
        assert_eq!(verified.mcp_catalog_count, 1);
        assert_eq!(verified.skills_catalog_count, 1);

        // Missing template `key` fails validation cleanly.
        let mut invalid = sample_unsigned_bundle();
        invalid["provider_templates"] = json!([{"name": "No Key"}]);
        assert!(matches!(
            validate_bundle_structure(&invalid),
            Err(CatalogBundleError::InvalidBundle(_))
        ));
    }
}
