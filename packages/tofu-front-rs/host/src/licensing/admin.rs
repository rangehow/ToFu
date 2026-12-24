//! Pure-Rust commercial issuer & zero-code Admin Console backend authority.
//!
//! Stores the operator's Ed25519 signing key (`issuer_key.json`, `0o600`) and
//! issued license ledger (`issued.json`, `0o600`) atomically under
//! `<data_dir>/licensing/`. Private key material is NEVER included in any
//! public API DTO (`IssuerPublicSummary`, `AdminOverview`, `AdminMintResult`).
//!
//! Initializing or rotating an issuer key appends its public key to
//! `<data_dir>/licensing/public_keys.json` so an unpinned source host trusts
//! both current and historical rotated signing keys without requiring server
//! restarts or manual environment variable edits.

pub(crate) mod fulfillment;

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::licensing::crypto::{normalize_tenant, SigningKeypair};
use crate::licensing::model::{
    CommercialTier, LicensePayload, LicenseSubject, LICENSE_PAYLOAD_SCHEMA,
};
use crate::licensing::store::{
    map_bounded_read_error, write_json_atomic, LicenseStore, StoreError,
};
use crate::routes::database_panel::{
    read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded, BoundedReadError,
};

const ISSUER_KEY_SCHEMA: &str = "tofu.license-issuer-key/v1";
const ISSUED_REGISTRY_SCHEMA: &str = "tofu.license-issued-registry/v1";

/// Bound JSON amounts to the exact integer range of the browser and CSV exporter.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Matches `licenseSubject.tenant_id.maxLength` in
/// `contracts/commercial_entitlements_v1.schema.json` and `licensing/model.rs`.
const LICENSE_SUBJECT_TENANT_ID_MAX_LEN: usize = 128;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Currency {
    Cny,
    Usd,
}

/// Operator record only. Never embed amounts or costs in signed customer payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payment {
    pub currency: Currency,
    pub amount_minor: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_minor: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PaymentSource {
    #[default]
    Manual,
    Afdian,
}

#[derive(Debug, Error)]
pub enum AdminError {
    #[error("issuer signing key is not initialized yet; initialize key first")]
    IssuerNotInitialized,
    #[error("Signing identity does not match the verification registry")]
    IssuerMismatch,
    #[error("invalid mint parameter: {0}")]
    InvalidInput(String),
    #[error("Order already fulfilled. Search the issued license ledger for the original order.")]
    DuplicateOrder,
    #[error("cryptographic signing failed: {0}")]
    Crypto(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredIssuerKey {
    schema: String,
    key_id: String,
    public_key_b64: String,
    private_pkcs8_b64: String,
    created_at: u64,
}

impl StoredIssuerKey {
    fn checked_pair(&self) -> Result<SigningKeypair, AdminError> {
        let pair = SigningKeypair::from_pkcs8_b64(&self.private_pkcs8_b64)
            .map_err(|e| AdminError::Crypto(e.to_string()))?;
        if self.schema != ISSUER_KEY_SCHEMA
            || self.public_key_b64 != pair.public_key_b64()
            || self.key_id != pair.key_id()
        {
            return Err(AdminError::IssuerMismatch);
        }
        Ok(pair)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuerPublicSummary {
    pub key_id: String,
    pub public_key_b64: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedLicenseRecord {
    pub license_id: String,
    pub key_id: String,
    pub tier: CommercialTier,
    pub owner_user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_email: Option<String>,
    pub seats: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_devices: Option<u32>,
    pub issued_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_until: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment: Option<Payment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_source: Option<PaymentSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refunded_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renewed_from: Option<String>,
    pub token: String,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredIssuedRegistry {
    schema: String,
    items: Vec<IssuedLicenseRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminStats {
    pub total_issued: usize,
    pub active_pro: usize,
    pub active_lab: usize,
    pub active_enterprise: usize,
    pub revoked_count: usize,
    pub estimated_arr_usd: u64,
    pub estimated_arr_cny: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminOverview {
    #[serde(skip)]
    pub(crate) issuer_valid: bool,
    pub as_of: u64,
    pub issuer: Option<IssuerPublicSummary>,
    pub trusted_public_keys: Vec<String>,
    pub revoked_ids: Vec<String>,
    pub stats: AdminStats,
    pub issued: Vec<IssuedLicenseRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminMintRequest {
    pub payment: Option<Payment>,
    #[serde(skip)]
    pub payment_source: PaymentSource,
    pub tier: CommercialTier,
    #[serde(default)]
    pub owner_prefix: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
    pub display_name: Option<String>,
    pub billing_email: Option<String>,
    pub seats: Option<u32>,
    pub max_devices: Option<u32>,
    pub days: Option<u64>,
    pub grace_days: Option<u64>,
    pub order_ref: Option<String>,
    pub note: Option<String>,
    pub count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminMintResult {
    pub key_id: String,
    pub public_key_b64: String,
    pub minted: Vec<IssuedLicenseRecord>,
}

fn clean_opt(raw: Option<String>, max_len: usize) -> Option<String> {
    raw.map(|s| s.trim().chars().take(max_len).collect::<String>())
        .filter(|s| !s.is_empty())
}

fn sanitize_slug(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

/// Authoritative revocation check shared by `admin_overview` and renewal successor checks.
/// `admin_set_revoked` mutates `revoked.json` rather than rewriting `issued.json`, so
/// `revoked.json` (plus `refunded_at`) governs whether a record is revoked.
pub(super) fn is_revoked_record(record: &IssuedLicenseRecord, revoked: &HashSet<&str>) -> bool {
    record.refunded_at.is_some() || revoked.contains(record.license_id.as_str())
}

impl AdminOverview {
    pub(crate) fn verification_check(&self) -> (&'static str, Option<String>) {
        let Some(issuer) = &self.issuer else {
            return ("missing", None);
        };
        if !self.issuer_valid {
            return ("invalid", None);
        }
        if !self.trusted_public_keys.contains(&issuer.public_key_b64) {
            return ("untrusted", None);
        }
        match super::distribution::fingerprint(&self.trusted_public_keys) {
            Some(digest) => ("ready", Some(format!("embedded/{digest}"))),
            None => ("invalid", None),
        }
    }
}

impl LicenseStore {
    // A per-instance mutex alone cannot serialize two issuer processes sharing a directory.
    fn lock_registry(&self) -> Result<fs::File, StoreError> {
        fs::create_dir_all(self.root_dir())?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root_dir().join("issuer.lock"))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    fn issuer_key_file(&self) -> PathBuf {
        self.root_dir().join("issuer_key.json")
    }

    fn issued_registry_file(&self) -> PathBuf {
        self.root_dir().join("issued.json")
    }

    fn read_issuer_key(&self) -> Result<Option<StoredIssuerKey>, StoreError> {
        let path = self.issuer_key_file();
        let raw =
            match read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            {
                Ok(raw) => raw,
                Err(BoundedReadError::NotFound) => return Ok(None),
                Err(err) => return Err(map_bounded_read_error(err, "issuer signing key")),
            };
        let parsed: StoredIssuerKey = serde_json::from_str(&raw)?;
        Ok(Some(parsed))
    }

    pub(super) fn read_issued_records(&self) -> Result<Vec<IssuedLicenseRecord>, StoreError> {
        let raw = match read_regular_nofollow_bounded(
            &self.issued_registry_file(),
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) {
            Ok(raw) => raw,
            Err(BoundedReadError::NotFound) => return Ok(Vec::new()),
            Err(err) => return Err(map_bounded_read_error(err, "issued license registry")),
        };
        let registry: StoredIssuedRegistry = serde_json::from_slice(&raw)?;
        if registry.schema != ISSUED_REGISTRY_SCHEMA {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Unknown license registry schema",
            )
            .into());
        }
        Ok(registry.items)
    }

    fn read_registry_list(&self, file: &str) -> Result<Vec<String>, StoreError> {
        let raw = match read_regular_nofollow_bounded(
            &self.root_dir().join(file),
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) {
            Ok(raw) => raw,
            Err(BoundedReadError::NotFound) => return Ok(Vec::new()),
            Err(err) => return Err(map_bounded_read_error(err, "license registry list")),
        };
        Ok(serde_json::from_slice::<Vec<String>>(&raw)?
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect())
    }

    fn append_trusted_public_key(&self, public_key_b64: &str) -> Result<(), StoreError> {
        let path = self.root_dir().join("public_keys.json");
        let mut keys = self.read_registry_list("public_keys.json")?;
        if !keys.iter().any(|k| k.trim() == public_key_b64) {
            keys.push(public_key_b64.to_owned());
            write_json_atomic(&path, &keys)?;
        }
        Ok(())
    }

    /// Return the operator's commercial admin overview (keys, stats, issued ledger).
    /// Never exposes private key bytes.
    pub fn admin_overview(&self, now_unix: u64) -> Result<AdminOverview, StoreError> {
        let stored = self.read_issuer_key()?;
        let issuer_valid = stored
            .as_ref()
            .is_some_and(|key| key.checked_pair().is_ok());
        let issuer = stored.map(|k| IssuerPublicSummary {
            key_id: k.key_id,
            public_key_b64: k.public_key_b64,
            created_at: k.created_at,
        });
        let trusted_public_keys = self.checked_trusted_public_keys()?;
        let revoked_ids = self.read_registry_list("revoked.json")?;
        let revoked_set: HashSet<&str> = revoked_ids.iter().map(String::as_str).collect();

        let mut issued = self.read_issued_records()?;
        let renewed: HashSet<String> = issued
            .iter()
            .filter(|record| !is_revoked_record(record, &revoked_set))
            .filter_map(|record| record.renewed_from.clone())
            .collect();
        let mut active_pro = 0usize;
        let mut active_lab = 0usize;
        let mut active_enterprise = 0usize;
        let mut revoked_count = 0usize;
        for item in &mut issued {
            item.revoked = is_revoked_record(item, &revoked_set);
            let expired = item
                .grace_until
                .or(item.expires_at)
                .is_some_and(|limit| now_unix >= limit);
            if item.revoked {
                revoked_count += 1;
            } else if !expired && !renewed.contains(&item.license_id) {
                match item.tier {
                    CommercialTier::Pro => active_pro += 1,
                    CommercialTier::Lab => active_lab += 1,
                    CommercialTier::Enterprise => active_enterprise += 1,
                    CommercialTier::SelfHosted | CommercialTier::Community => {}
                }
            }
        }
        issued.sort_by(|a, b| {
            b.issued_at
                .cmp(&a.issued_at)
                .then_with(|| b.license_id.cmp(&a.license_id))
        });

        let stats = AdminStats {
            total_issued: issued.len(),
            active_pro,
            active_lab,
            active_enterprise,
            revoked_count,
            // Legacy wire fields. Issuing a license never establishes recurring revenue.
            estimated_arr_usd: 0,
            estimated_arr_cny: 0,
        };

        Ok(AdminOverview {
            issuer_valid,
            as_of: now_unix,
            issuer,
            trusted_public_keys,
            revoked_ids,
            stats,
            issued,
        })
    }

    /// Initialize (or rotate, when `rotate = true`) the Ed25519 issuer keypair
    /// and automatically register its public key in `public_keys.json`.
    pub fn init_issuer_key(
        &self,
        rotate: bool,
        now_unix: u64,
    ) -> Result<IssuerPublicSummary, AdminError> {
        let _lock = self.admin_mutation_lock();
        let _file_lock = self.lock_registry()?;
        if !rotate {
            if let Some(existing) = self.read_issuer_key()? {
                existing.checked_pair()?;
                self.append_trusted_public_key(&existing.public_key_b64)?;
                return Ok(IssuerPublicSummary {
                    key_id: existing.key_id,
                    public_key_b64: existing.public_key_b64,
                    created_at: existing.created_at,
                });
            }
        }

        let kp = SigningKeypair::generate().map_err(|e| AdminError::Crypto(e.to_string()))?;
        let stored = StoredIssuerKey {
            schema: ISSUER_KEY_SCHEMA.to_owned(),
            key_id: kp.key_id(),
            public_key_b64: kp.public_key_b64(),
            private_pkcs8_b64: kp.private_pkcs8_b64(),
            created_at: now_unix,
        };
        write_json_atomic(&self.issuer_key_file(), &stored)?;
        self.append_trusted_public_key(&stored.public_key_b64)?;

        Ok(IssuerPublicSummary {
            key_id: stored.key_id,
            public_key_b64: stored.public_key_b64,
            created_at: stored.created_at,
        })
    }

    /// Mint one or a batch (`1..=100`) of signed offline Ed25519 commercial
    /// licenses and record them in `issued.json`.
    pub fn admin_mint(
        &self,
        req: AdminMintRequest,
        now_unix: u64,
    ) -> Result<AdminMintResult, AdminError> {
        self.admin_mint_with_renewal(req, None, now_unix)
    }

    pub(crate) fn admin_mint_with_renewal(
        &self,
        req: AdminMintRequest,
        renew_license_id: Option<&str>,
        now_unix: u64,
    ) -> Result<AdminMintResult, AdminError> {
        if matches!(
            req.tier,
            CommercialTier::SelfHosted | CommercialTier::Community
        ) {
            return Err(AdminError::InvalidInput(
                "cannot mint a commercial token for Community or Self-Hosted tier".to_owned(),
            ));
        }
        let count = req.count.unwrap_or(1);
        if count == 0 || count > 100 {
            return Err(AdminError::InvalidInput(
                "count must be between 1 and 100".to_owned(),
            ));
        }
        let seats = req.seats.unwrap_or(if req.tier == CommercialTier::Lab {
            25
        } else {
            1
        });
        if seats == 0 || seats > 10_000 {
            return Err(AdminError::InvalidInput(
                "seats must be between 1 and 10000".to_owned(),
            ));
        }

        let _lock = self.admin_mutation_lock();
        let _file_lock = self.lock_registry()?;
        let stored_key = self
            .read_issuer_key()?
            .ok_or(AdminError::IssuerNotInitialized)?;
        let kp = stored_key.checked_pair()?;
        // Read again under both mutation locks. The UI snapshot is advisory.
        let registry = self.read_registry_list("public_keys.json")?;
        if !registry.contains(&stored_key.public_key_b64)
            || super::distribution::fingerprint(&registry).is_none()
        {
            return Err(AdminError::IssuerMismatch);
        }

        let order_ref = req.order_ref.as_ref().map(|s| s.trim().to_owned());
        if order_ref.as_ref().is_some_and(|s| {
            s.is_empty() || s.chars().count() > 120 || s.chars().any(char::is_control)
        }) {
            return Err(AdminError::InvalidInput("invalid order_ref".into()));
        }
        if req
            .tenant_id
            .as_deref()
            .is_some_and(|raw| raw.chars().any(char::is_control))
        {
            return Err(AdminError::InvalidInput("invalid tenant_id".into()));
        }
        let tenant_id = normalize_tenant(req.tenant_id.as_deref()).map(str::to_owned);
        if tenant_id
            .as_deref()
            .is_some_and(|s| s.chars().count() > LICENSE_SUBJECT_TENANT_ID_MAX_LEN)
        {
            return Err(AdminError::InvalidInput("invalid tenant_id".into()));
        }
        if let Some(payment) = &req.payment {
            if count != 1
                || order_ref.is_none()
                || req.days.unwrap_or(0) == 0
                || !(1..=MAX_SAFE_INTEGER).contains(&payment.amount_minor)
                || payment
                    .cost_minor
                    .is_some_and(|cost| cost > MAX_SAFE_INTEGER)
            {
                return Err(AdminError::InvalidInput(
                    "a payment needs one license, an order_ref, a positive term and valid minor units".into(),
                ));
            }
        }
        if req.grace_days.is_some_and(|days| days > 90) || req.max_devices == Some(0) {
            return Err(AdminError::InvalidInput(
                "invalid grace_days or max_devices".into(),
            ));
        }
        let mut existing = self.read_issued_records()?;
        if order_ref.is_some() && existing.iter().any(|item| item.order_ref == order_ref) {
            return Err(AdminError::DuplicateOrder);
        }
        let previous = renew_license_id
            .map(|id| {
                self.renewal_record(&existing, id, &req, tenant_id.as_deref(), seats, now_unix)
            })
            .transpose()?;
        let starts_at = previous
            .and_then(|old| old.expires_at)
            .unwrap_or(now_unix)
            .max(now_unix);
        let expires_at = req
            .days
            .filter(|days| *days > 0)
            .map(|days| fulfillment::extend(starts_at, days))
            .transpose()?;
        let grace_until = expires_at
            .map(|end| fulfillment::extend(end, req.grace_days.unwrap_or(7)))
            .transpose()?;

        let (prefix, display_name, billing_email) = match previous {
            Some(old) => (
                old.owner_user_id.clone(),
                old.display_name.clone(),
                old.billing_email.clone(),
            ),
            None => (
                sanitize_slug(&req.owner_prefix, "customer"),
                clean_opt(req.display_name, 120),
                clean_opt(req.billing_email, 160),
            ),
        };
        let note = clean_opt(req.note, 240);

        let mut minted = Vec::with_capacity(count);
        for idx in 1..=count {
            let nonce = crate::routes::random_hex(16).map_err(AdminError::Crypto)?;
            let license_id = format!("lic_{}_{nonce}", req.tier.as_str());
            let owner_user_id = if count == 1 {
                prefix.clone()
            } else {
                format!("{prefix}_{idx:03}")
            };
            let payload = LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
                license_id: license_id.clone(),
                issuer: "tofu.studio".to_owned(),
                subject: LicenseSubject {
                    owner_user_id: owner_user_id.clone(),
                    tenant_id: tenant_id.clone(),
                    display_name: display_name.clone(),
                    billing_email: billing_email.clone(),
                },
                tier: req.tier,
                seats,
                max_devices: previous
                    .map(|old| old.max_devices)
                    .unwrap_or_else(|| req.max_devices.or_else(|| req.tier.default_max_devices())),
                issued_at: now_unix,
                expires_at,
                grace_until,
                extra_features: vec![],
                denied_features: vec![],
                order_ref: order_ref.clone(),
            };
            let token = kp
                .sign_license(&payload)
                .map_err(|e| AdminError::Crypto(e.to_string()))?;
            minted.push(IssuedLicenseRecord {
                license_id,
                key_id: kp.key_id(),
                tier: req.tier,
                owner_user_id,
                tenant_id: tenant_id.clone(),
                display_name: display_name.clone(),
                billing_email: billing_email.clone(),
                seats,
                max_devices: payload.max_devices,
                issued_at: now_unix,
                expires_at,
                grace_until,
                order_ref: order_ref.clone(),
                note: note.clone(),
                payment: req.payment.clone(),
                payment_source: req.payment.as_ref().map(|_| req.payment_source),
                delivered_at: None,
                refunded_at: None,
                renewed_from: renew_license_id.map(str::to_owned),
                token,
                revoked: false,
            });
        }

        existing.extend(minted.iter().cloned());
        let reg = StoredIssuedRegistry {
            schema: ISSUED_REGISTRY_SCHEMA.to_owned(),
            items: existing,
        };
        write_json_atomic(&self.issued_registry_file(), &reg)?;

        Ok(AdminMintResult {
            key_id: stored_key.key_id,
            public_key_b64: stored_key.public_key_b64,
            minted,
        })
    }

    /// Revoke or restore a `license_id`, immediately updating `revoked.json`
    /// so `LicenseStore` invalidates any cached entitlement on the next read.
    pub fn admin_set_revoked(
        &self,
        license_id: &str,
        revoked: bool,
        now_unix: u64,
    ) -> Result<AdminOverview, AdminError> {
        let clean_id = license_id.trim();
        if clean_id.is_empty() || clean_id.len() > 160 {
            return Err(AdminError::InvalidInput("invalid license_id".to_owned()));
        }
        {
            let _lock = self.admin_mutation_lock();
            let _file_lock = self.lock_registry()?;
            let issued = self.read_issued_records()?;
            let Some(record) = issued.iter().find(|r| r.license_id == clean_id) else {
                return Err(AdminError::InvalidInput(format!(
                    "unknown license_id: {clean_id}"
                )));
            };
            if !revoked && record.refunded_at.is_some() {
                return Err(AdminError::InvalidInput(
                    "Refunded licenses cannot be restored".into(),
                ));
            }
            let mut list = self.read_registry_list("revoked.json")?;
            if revoked {
                if !list.iter().any(|id| id == clean_id) {
                    list.push(clean_id.to_owned());
                }
            } else {
                list.retain(|id| id != clean_id);
            }
            list.sort();
            write_json_atomic(&self.root_dir().join("revoked.json"), &list)?;
        }
        Ok(self.admin_overview(now_unix)?)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::licensing::model::LicenseStatus;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-licensing-admin-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn preflight_never_signs_without_matching_issuer_and_public_registry() {
        let dir = tempfile::tempdir().unwrap();
        let store = LicenseStore::new(dir.path(), vec![]);
        let key = store.init_issuer_key(false, 100).unwrap();
        let registry = store.root_dir().join("public_keys.json");
        let attempt = || {
            let req = serde_json::from_value(serde_json::json!({
                "tier":"pro","days":365,"order_ref":"DEMO","payment":{"currency":"CNY","amount_minor":19900}
            })).unwrap();
            store.admin_mint(req, 110)
        };
        for contents in [
            serde_json::json!([]),
            serde_json::json!([key.public_key_b64, "broken"]),
        ] {
            write_json_atomic(&registry, &contents).unwrap();
            assert!(attempt().is_err());
            assert!(!store.issued_registry_file().exists());
        }
        write_json_atomic(&registry, &Vec::<String>::new()).unwrap();
        assert_eq!(
            store.admin_overview(110).unwrap().verification_check(),
            ("untrusted", None)
        );
        for _ in 0..2 {
            let restored = store.init_issuer_key(false, 110).unwrap();
            assert_eq!(restored.key_id, key.key_id);
            assert_eq!(restored.created_at, key.created_at);
            let report = store.admin_overview(110).unwrap();
            assert_eq!(report.trusted_public_keys, vec![key.public_key_b64.clone()]);
            let (status, verification) = report.verification_check();
            assert_eq!(status, "ready");
            assert!(verification.unwrap().starts_with("embedded/"));
        }
        let mut corrupted = store.read_issuer_key().unwrap().unwrap();
        corrupted.key_id = "wrong".to_owned();
        write_json_atomic(&store.issuer_key_file(), &corrupted).unwrap();
        assert!(attempt().is_err());
        assert!(store.init_issuer_key(false, 111).is_err());
        assert_eq!(
            store.admin_overview(111).unwrap().verification_check(),
            ("invalid", None)
        );
        assert!(!store.issued_registry_file().exists());
    }

    #[test]
    fn paid_fulfillment_and_renewal_survive_restart_without_losing_paid_time() {
        use fulfillment::Action::{Delivered, Refunded};
        let dir = tempfile::tempdir().unwrap();
        let store = LicenseStore::new(dir.path(), vec![]);
        let key = store.init_issuer_key(false, 100).unwrap();
        let order = |no: &str| {
            serde_json::from_value::<AdminMintRequest>(serde_json::json!({
            "tier":"pro","days":365,"order_ref":no,"payment":{"currency":"CNY","amount_minor":19900}
        })).unwrap()
        };
        let mut no_term = order("no-term");
        no_term.days = None;
        assert!(store.admin_mint(no_term, 101).is_err());
        let mut first = order("A");
        first.owner_prefix = "alice".into();
        let old = store.admin_mint(first, 101).unwrap().minted.remove(0);
        let id = &old.license_id;
        store.confirm_fulfillment(id, Delivered, 102).unwrap();
        let store = LicenseStore::new(dir.path(), vec![]);
        assert_eq!(
            store
                .confirm_fulfillment(id, Delivered, 103)
                .unwrap()
                .issued[0]
                .delivered_at,
            Some(102)
        );
        let renew = |req, time| store.admin_mint_with_renewal(req, Some(id), time);
        let mut unpaid = order("B");
        unpaid.payment = None;
        assert!(renew(unpaid, 104).is_err());
        let mut other = order("B");
        other.tenant_id = Some("outside".into());
        assert!(renew(other, 104).is_err());
        let mut forever = order("B");
        forever.days = Some(0);
        assert!(renew(forever, 104).is_err());
        let new = renew(order("B"), 104).unwrap().minted.remove(0);
        assert_eq!(new.expires_at, Some(101 + 730 * 86400));
        assert_eq!(new.owner_user_id, "alice");
        assert_eq!(new.renewed_from.as_deref(), Some(id.as_str()));
        assert_eq!(new.delivered_at, None);
        assert_eq!(store.admin_overview(105).unwrap().stats.active_pro, 1);
        assert!(renew(order("C"), 105).is_err());
        assert!(store.confirm_fulfillment(id, Refunded, 105).is_err());
        let customer = LicenseStore::new(dir.path(), vec![key.public_key_b64]);
        let active = customer.activate("1", None, &new.token, 105).unwrap();
        assert_eq!(active.report.expires_at, new.expires_at);
        store
            .confirm_fulfillment(&new.license_id, Refunded, 106)
            .unwrap();
        assert_eq!(
            store
                .confirm_fulfillment(&new.license_id, Refunded, 107)
                .unwrap()
                .issued[0]
                .refunded_at,
            Some(106)
        );
        assert_eq!(
            customer.status("1", None, 108).unwrap().report.status,
            LicenseStatus::Revoked
        );
        assert!(store
            .admin_set_revoked(&new.license_id, false, 109)
            .is_err());
        assert!(store
            .confirm_fulfillment(&new.license_id, Delivered, 109)
            .is_err());
        assert!(renew(order("B"), 110).is_err());
        let later = old.expires_at.unwrap() + 86400;
        let next = renew(order("C"), later).unwrap().minted.remove(0);
        assert_eq!(next.expires_at, Some(later + 365 * 86400));
        let trial = store
            .admin_mint(
                serde_json::from_value(serde_json::json!({"tier":"pro","days":14})).unwrap(),
                later,
            )
            .unwrap()
            .minted
            .remove(0);
        assert!(store
            .confirm_fulfillment(&trial.license_id, Delivered, later)
            .is_err());
        assert!(store
            .confirm_fulfillment(&trial.license_id, Refunded, later)
            .is_err());
        assert!(store
            .confirm_fulfillment("missing", Delivered, later)
            .is_err());
    }

    #[test]
    fn paid_order_serializes_across_stores_and_corrupt_registry_blocks_writes() {
        let dir = temp_dir("order");
        let store = LicenseStore::new(&dir, vec![]);
        store.init_issuer_key(false, 100).unwrap();
        let request: AdminMintRequest = serde_json::from_value(serde_json::json!({
            "tier":"pro", "days":365, "order_ref":"PAY-1",
            "payment": {"currency":"USD","amount_minor":9900, "cost_minor":120}
        }))
        .unwrap();
        let other = LicenseStore::new(&dir, vec![]);
        let (a, b) = std::thread::scope(|scope| {
            let task = scope.spawn(|| other.admin_mint(request.clone(), 101));
            (store.admin_mint(request.clone(), 101), task.join().unwrap())
        });
        assert!(matches!(
            (a, b),
            (Ok(_), Err(AdminError::DuplicateOrder)) | (Err(AdminError::DuplicateOrder), Ok(_))
        ));
        let saved = other.admin_overview(102).unwrap();
        assert_eq!(saved.issued.len(), 1);
        let item = &saved.issued[0];
        assert_eq!(item.payment.as_ref().unwrap().amount_minor, 9900);
        store
            .admin_set_revoked(&item.license_id, true, 103)
            .unwrap();
        assert!(matches!(
            other.admin_mint(request.clone(), 104),
            Err(AdminError::DuplicateOrder)
        ));
        fs::write(store.root_dir().join("revoked.json"), b"broken").unwrap();
        assert!(store
            .admin_set_revoked(&item.license_id, false, 105)
            .is_err());
        fs::write(store.issued_registry_file(), b"broken").unwrap();
        assert!(matches!(
            store.admin_mint(request, 105),
            Err(AdminError::Store(_))
        ));
        assert_eq!(fs::read(store.issued_registry_file()).unwrap(), b"broken");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn init_key_mint_activate_revoke_and_restore_end_to_end() {
        let dir = temp_dir("e2e");
        let store = LicenseStore::new(&dir, vec![]);

        // Before init: mint fails closed
        let err = store
            .admin_mint(
                AdminMintRequest {
                    payment: None,
                    payment_source: Default::default(),
                    tier: CommercialTier::Pro,
                    owner_prefix: "buyer".to_owned(),
                    tenant_id: None,
                    display_name: None,
                    billing_email: None,
                    seats: None,
                    max_devices: None,
                    days: Some(365),
                    grace_days: Some(7),
                    order_ref: None,
                    note: None,
                    count: Some(1),
                },
                1_700_000_000,
            )
            .expect_err("must require issuer key");
        assert!(matches!(err, AdminError::IssuerNotInitialized));

        // Init keypair is idempotent unless rotate=true
        let k1 = store.init_issuer_key(false, 1_700_000_000).expect("init");
        let k1_again = store.init_issuer_key(false, 1_700_000_010).expect("same");
        assert_eq!(k1.key_id, k1_again.key_id);
        assert_eq!(k1.public_key_b64, k1_again.public_key_b64);

        // Mint 2 Pro licenses
        let minted = store
            .admin_mint(
                AdminMintRequest {
                    payment: None,
                    payment_source: Default::default(),
                    tier: CommercialTier::Pro,
                    owner_prefix: "earlybird".to_owned(),
                    tenant_id: None,
                    display_name: Some("Alice".to_owned()),
                    billing_email: Some("alice@uni.edu".to_owned()),
                    seats: Some(1),
                    max_devices: Some(5),
                    days: Some(365),
                    grace_days: Some(7),
                    order_ref: Some("AFD-2026-001".to_owned()),
                    note: Some("Early bird".to_owned()),
                    count: Some(2),
                },
                1_700_000_020,
            )
            .expect("mint");
        assert_eq!(minted.minted.len(), 2);

        // A commercial installation cannot make a locally generated key authoritative.
        let unrelated = SigningKeypair::generate().unwrap();
        let distribution = LicenseStore::new(&dir, vec![unrelated.public_key_b64()]);
        assert!(matches!(
            distribution.activate("1", None, &minted.minted[0].token, 1_700_000_030),
            Err(StoreError::Rejected {
                status: LicenseStatus::InvalidSignature,
                ..
            })
        ));
        let official = LicenseStore::new(&dir, vec![k1.public_key_b64.clone()]);
        assert!(official
            .activate("1", None, &minted.minted[0].token, 1_700_000_030)
            .is_ok());

        // Customer activates minted token immediately without manual env vars
        let first = &minted.minted[0];
        let activated = store
            .activate("1", None, &first.token, 1_700_000_030)
            .expect("activate");
        assert_eq!(activated.report.tier, CommercialTier::Pro);
        assert_eq!(activated.report.status, LicenseStatus::Active);

        // Unpaid inventory creates no revenue and never leaks the private key
        let ov = store.admin_overview(1_700_000_040).expect("overview");
        assert_eq!(ov.stats.total_issued, 2);
        assert_eq!(ov.stats.active_pro, 2);
        assert_eq!(ov.stats.estimated_arr_usd, 0);
        assert_eq!(ov.stats.estimated_arr_cny, 0);
        let serialized = serde_json::to_string(&ov).expect("json");
        assert!(!serialized.contains("private_pkcs8"));

        // Revoking immediately downgrades owner 1 back to Community
        let ov_rev = store
            .admin_set_revoked(&first.license_id, true, 1_700_000_050)
            .expect("revoke");
        assert_eq!(ov_rev.stats.revoked_count, 1);
        assert_eq!(ov_rev.stats.active_pro, 1);
        let after_rev = store.status("1", None, 1_700_000_060).expect("status");
        assert_eq!(after_rev.report.status, LicenseStatus::Revoked);
        assert_eq!(after_rev.report.tier, CommercialTier::Community);

        // Restoring immediately re-enables Pro
        store
            .admin_set_revoked(&first.license_id, false, 1_700_000_070)
            .expect("unrevoke");
        let restored = store.status("1", None, 1_700_000_080).expect("restored");
        assert_eq!(restored.report.status, LicenseStatus::Active);
        assert_eq!(restored.report.tier, CommercialTier::Pro);

        // Rotating key keeps previous key trusted so existing tokens stay valid
        let k2 = store.init_issuer_key(true, 1_700_000_090).expect("rotate");
        assert_ne!(k2.key_id, k1.key_id);
        let still_ok = store.status("1", None, 1_700_000_100).expect("still valid");
        assert_eq!(still_ok.report.tier, CommercialTier::Pro);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_mint_binds_and_validates_optional_tenant_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = 1_710_000_000;
        let issuer = LicenseStore::new(dir.path(), vec![]);
        let key = issuer.init_issuer_key(false, now).expect("init issuer");
        let store = LicenseStore::new(dir.path(), vec![key.public_key_b64]);

        let tenant_req: AdminMintRequest = serde_json::from_value(serde_json::json!({
            "tier": "pro",
            "owner_prefix": "1",
            "tenant_id": " tenant-a ",
            "days": 30,
            "count": 1
        }))
        .expect("AdminMintRequest must accept optional tenant_id");
        let minted = issuer
            .admin_mint(tenant_req, now + 1)
            .expect("mint tenant-bound token");
        assert_eq!(minted.minted.len(), 1);
        assert_eq!(minted.minted[0].tenant_id.as_deref(), Some("tenant-a"));
        let record_json = serde_json::to_value(&minted.minted[0]).expect("serialize record");
        assert_eq!(record_json["tenant_id"], "tenant-a");

        let token = &minted.minted[0].token;
        let active = store
            .activate("1", Some("tenant-a"), token, now + 2)
            .expect("matching tenant activates");
        assert_eq!(active.report.tier, CommercialTier::Pro);
        assert_eq!(active.report.subject.tenant_id.as_deref(), Some("tenant-a"));

        assert!(matches!(
            store.activate("1", Some("tenant-b"), token, now + 2),
            Err(StoreError::Rejected {
                status: LicenseStatus::Malformed,
                ..
            })
        ));
        assert!(matches!(
            store.activate("1", None, token, now + 2),
            Err(StoreError::Rejected {
                status: LicenseStatus::Malformed,
                ..
            })
        ));

        // Omitted and whitespace-only tenant_id normalize to personal scope (omitted on the wire).
        for payload in [
            serde_json::json!({"tier": "pro", "owner_prefix": "1", "days": 30}),
            serde_json::json!({"tier": "pro", "owner_prefix": "1", "tenant_id": "   ", "days": 30}),
        ] {
            let req: AdminMintRequest = serde_json::from_value(payload).expect("personal req");
            let res = issuer.admin_mint(req, now + 3).expect("mint personal");
            let json = serde_json::to_value(&res.minted[0]).expect("serialize personal record");
            assert!(json.get("tenant_id").is_none());
            assert!(store
                .activate("1", None, &res.minted[0].token, now + 4)
                .is_ok());
            assert!(matches!(
                store.activate("1", Some("tenant-a"), &res.minted[0].token, now + 4),
                Err(StoreError::Rejected {
                    status: LicenseStatus::Malformed,
                    ..
                })
            ));
        }

        // Control characters and values exceeding licenseSubject.tenant_id.maxLength (128) fail closed.
        let too_long = "a".repeat(129);
        for bad in [
            "tenant\x00a",
            "tenant\na",
            "tenant\ra",
            "tenant\ta",
            "tenant-a\n",
            too_long.as_str(),
        ] {
            let req: AdminMintRequest = serde_json::from_value(serde_json::json!({
                "tier": "pro",
                "owner_prefix": "1",
                "tenant_id": bad,
            }))
            .expect("deserialize bad tenant_id");
            assert!(
                matches!(
                    issuer.admin_mint(req, now + 5),
                    Err(AdminError::InvalidInput(_))
                ),
                "expected InvalidInput for tenant_id={bad:?}"
            );
        }

        // Exact 128-char boundary succeeds.
        let max_len = "a".repeat(128);
        let boundary_req = AdminMintRequest {
            payment: None,
            payment_source: Default::default(),
            tier: CommercialTier::Pro,
            owner_prefix: "1".to_owned(),
            tenant_id: Some(max_len.clone()),
            display_name: None,
            billing_email: None,
            seats: None,
            max_devices: None,
            days: Some(30),
            grace_days: None,
            order_ref: None,
            note: None,
            count: Some(1),
        };
        let boundary = issuer
            .admin_mint(boundary_req, now + 6)
            .expect("128-char tenant_id succeeds");
        assert_eq!(
            boundary.minted[0].tenant_id.as_deref(),
            Some(max_len.as_str())
        );

        // Overview preserves tenant_id and deserializes legacy issued records lacking tenant_id.
        let mut legacy_json = serde_json::to_value(&boundary.minted[0]).expect("serialize");
        legacy_json
            .as_object_mut()
            .expect("object")
            .remove("tenant_id");
        let legacy_record: IssuedLicenseRecord =
            serde_json::from_value(legacy_json).expect("legacy record deserializes");
        assert_eq!(legacy_record.tenant_id, None);
        let overview = issuer.admin_overview(now + 7).expect("overview");
        assert!(overview
            .issued
            .iter()
            .any(|item| item.license_id == minted.minted[0].license_id
                && item.tenant_id.as_deref() == Some("tenant-a")));
    }

    #[test]
    fn renewal_normalizes_padded_and_blank_tenants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        store.init_issuer_key(false, 100).expect("init issuer");
        let order = |no: &str, tenant: Option<&str>| {
            let mut value = serde_json::json!({
                "tier": "pro",
                "days": 30,
                "order_ref": no,
                "payment": {"currency": "CNY", "amount_minor": 19900}
            });
            if let Some(t) = tenant {
                value["tenant_id"] = serde_json::json!(t);
            }
            serde_json::from_value::<AdminMintRequest>(value).expect("mint req")
        };

        let tenant_old = store
            .admin_mint(order("T-1", Some("tenant-a")), 101)
            .expect("mint tenant-a")
            .minted
            .remove(0);
        let personal_old = store
            .admin_mint(order("P-1", None), 101)
            .expect("mint personal")
            .minted
            .remove(0);

        // Simulate legacy unnormalized tenant_id entries in issued.json.
        let mut reg: StoredIssuedRegistry =
            serde_json::from_slice(&fs::read(store.issued_registry_file()).expect("read registry"))
                .expect("parse registry");
        for item in &mut reg.items {
            if item.license_id == tenant_old.license_id {
                item.tenant_id = Some("  tenant-a  ".to_owned());
            } else if item.license_id == personal_old.license_id {
                item.tenant_id = Some("   ".to_owned());
            }
        }
        write_json_atomic(&store.issued_registry_file(), &reg).expect("write registry");

        // Direct renewal_record call with padded/blank caller tenant must also normalize.
        let records = store.read_issued_records().expect("records");
        assert!(store
            .renewal_record(
                &records,
                &tenant_old.license_id,
                &order("T-check", Some("tenant-a")),
                Some(" tenant-a "),
                1,
                102,
            )
            .is_ok());
        assert!(store
            .renewal_record(
                &records,
                &personal_old.license_id,
                &order("P-check", None),
                Some("   "),
                1,
                102,
            )
            .is_ok());

        // Mismatched tenants remain rejected.
        for wrong in [Some("tenant-b"), None, Some("   ")] {
            assert!(store
                .admin_mint_with_renewal(order("T-bad", wrong), Some(&tenant_old.license_id), 102)
                .is_err());
        }
        assert!(store
            .admin_mint_with_renewal(
                order("P-bad", Some("tenant-a")),
                Some(&personal_old.license_id),
                102,
            )
            .is_err());

        // Normalized matches succeed and record canonical tenant_id.
        let tenant_new = store
            .admin_mint_with_renewal(
                order("T-2", Some(" tenant-a ")),
                Some(&tenant_old.license_id),
                103,
            )
            .expect("renew padded tenant")
            .minted
            .remove(0);
        assert_eq!(tenant_new.tenant_id.as_deref(), Some("tenant-a"));

        let personal_new = store
            .admin_mint_with_renewal(order("P-2", None), Some(&personal_old.license_id), 103)
            .expect("renew blank tenant as personal")
            .minted
            .remove(0);
        assert_eq!(personal_new.tenant_id, None);
    }

    #[test]
    fn revoked_renewal_unblocks_predecessor_renewal_and_refund() {
        use fulfillment::Action::{Delivered, Refunded};
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        store.init_issuer_key(false, 100).expect("init issuer");
        let order = |no: &str| {
            serde_json::from_value::<AdminMintRequest>(serde_json::json!({
                "tier": "pro",
                "days": 30,
                "order_ref": no,
                "payment": {"currency": "CNY", "amount_minor": 19900}
            }))
            .expect("mint req")
        };

        // Chain 1: revoking renewal via revoked.json (without refund) unblocks renewing predecessor.
        let old1 = store
            .admin_mint(order("O1"), 101)
            .expect("old1")
            .minted
            .remove(0);
        let ren1 = store
            .admin_mint_with_renewal(order("R1"), Some(&old1.license_id), 102)
            .expect("ren1")
            .minted
            .remove(0);
        assert!(store
            .admin_mint_with_renewal(order("R2"), Some(&old1.license_id), 103)
            .is_err());
        assert!(store
            .confirm_fulfillment(&old1.license_id, Refunded, 103)
            .is_err());

        let overview = store
            .admin_set_revoked(&ren1.license_id, true, 104)
            .expect("revoke ren1");
        assert_eq!(overview.stats.active_pro, 1);

        let ren2 = store
            .admin_mint_with_renewal(order("R2"), Some(&old1.license_id), 105)
            .expect("renew old1 after revoking ren1")
            .minted
            .remove(0);
        assert_eq!(ren2.renewed_from.as_deref(), Some(old1.license_id.as_str()));

        // Chain 2: revoking renewal without refund unblocks delivering and refunding predecessor.
        let old2 = store
            .admin_mint(order("O2"), 106)
            .expect("old2")
            .minted
            .remove(0);
        let ren3 = store
            .admin_mint_with_renewal(order("R3"), Some(&old2.license_id), 107)
            .expect("ren3")
            .minted
            .remove(0);
        assert!(store
            .confirm_fulfillment(&old2.license_id, Delivered, 108)
            .is_err());
        assert!(store
            .confirm_fulfillment(&old2.license_id, Refunded, 108)
            .is_err());
        store
            .admin_set_revoked(&ren3.license_id, true, 109)
            .expect("revoke ren3");
        let delivered = store
            .confirm_fulfillment(&old2.license_id, Delivered, 110)
            .expect("deliver old2 after revoking ren3");
        assert!(delivered
            .issued
            .iter()
            .find(|r| r.license_id == old2.license_id)
            .expect("old2 in overview")
            .delivered_at
            .is_some());
        let refunded = store
            .confirm_fulfillment(&old2.license_id, Refunded, 111)
            .expect("refund old2 after revoking ren3");
        assert_eq!(
            refunded
                .issued
                .iter()
                .find(|r| r.license_id == old2.license_id)
                .expect("old2 in overview")
                .refunded_at,
            Some(111)
        );

        // Chain 3: restoring a revoked renewal blocks predecessor again, and a stale
        // `revoked: true` flag in issued.json absent from revoked.json does not bypass
        // admin_overview's authoritative revocation check.
        let old3 = store
            .admin_mint(order("O3"), 112)
            .expect("old3")
            .minted
            .remove(0);
        let ren4 = store
            .admin_mint_with_renewal(order("R4"), Some(&old3.license_id), 113)
            .expect("ren4")
            .minted
            .remove(0);
        store
            .admin_set_revoked(&ren4.license_id, true, 114)
            .expect("revoke ren4");
        store
            .admin_set_revoked(&ren4.license_id, false, 115)
            .expect("restore ren4");
        assert!(store
            .confirm_fulfillment(&old3.license_id, Refunded, 116)
            .is_err());
        assert!(store
            .admin_mint_with_renewal(order("R5"), Some(&old3.license_id), 116)
            .is_err());

        let mut reg: StoredIssuedRegistry =
            serde_json::from_slice(&fs::read(store.issued_registry_file()).expect("read registry"))
                .expect("parse registry");
        reg.items
            .iter_mut()
            .find(|r| r.license_id == ren4.license_id)
            .expect("ren4")
            .revoked = true;
        write_json_atomic(&store.issued_registry_file(), &reg).expect("write registry");
        let ov = store.admin_overview(117).expect("overview");
        assert!(
            !ov.issued
                .iter()
                .find(|r| r.license_id == ren4.license_id)
                .expect("ren4 in overview")
                .revoked
        );
        assert!(store
            .admin_mint_with_renewal(order("R5"), Some(&old3.license_id), 117)
            .is_err());
        assert!(store
            .confirm_fulfillment(&old3.license_id, Refunded, 117)
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn admin_reads_reject_symlinks_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let seed_dir = tempfile::tempdir().expect("seed_dir");
        let seed_store = LicenseStore::new(seed_dir.path(), vec![]);
        let key_summary = seed_store.init_issuer_key(false, 100).expect("seed key");
        let mint_req: AdminMintRequest = serde_json::from_value(serde_json::json!({
            "tier": "pro",
            "days": 30
        }))
        .expect("mint req");
        seed_store.admin_mint(mint_req, 101).expect("seed mint");
        let seed_root = seed_store.root_dir();

        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).expect("mkdir outside");
        let ext_key = outside.join("issuer_key.json");
        let ext_issued = outside.join("issued.json");
        let ext_revoked = outside.join("revoked.json");
        let ext_pks = outside.join("public_keys.json");
        fs::copy(seed_root.join("issuer_key.json"), &ext_key).expect("copy key");
        fs::copy(seed_root.join("issued.json"), &ext_issued).expect("copy issued");
        fs::write(&ext_revoked, "[\"lic_ext\"]").expect("write revoked");
        fs::write(
            &ext_pks,
            serde_json::to_vec(&vec![&key_summary.public_key_b64]).expect("json"),
        )
        .expect("write pks");

        let assert_symlink_err = |err: StoreError, label: &str| {
            assert!(
                matches!(
                    err,
                    StoreError::Io(ref io)
                        if io.kind() != std::io::ErrorKind::NotFound
                            && io.to_string().contains("symlink")
                ),
                "expected symlink Io error for {label}, got {err:?}"
            );
        };

        // 1. Live symlinked issuer_key.json
        let s1_dir = tempfile::tempdir().expect("s1");
        let s1 = LicenseStore::new(s1_dir.path(), vec![]);
        fs::create_dir_all(s1.root_dir()).expect("mkdir");
        symlink(&ext_key, s1.issuer_key_file()).expect("symlink key");
        assert_symlink_err(
            s1.read_issuer_key().expect_err("symlink issuer_key"),
            "issuer_key",
        );
        assert!(matches!(
            s1.init_issuer_key(false, 102),
            Err(AdminError::Store(StoreError::Io(_)))
        ));

        // 2. Dangling symlinked issuer_key.json (must NOT be treated as None)
        let s2_dir = tempfile::tempdir().expect("s2");
        let s2 = LicenseStore::new(s2_dir.path(), vec![]);
        fs::create_dir_all(s2.root_dir()).expect("mkdir");
        symlink(outside.join("missing.json"), s2.issuer_key_file()).expect("dangling key");
        assert_symlink_err(
            s2.read_issuer_key().expect_err("dangling issuer_key"),
            "dangling issuer_key",
        );

        // 3. Symlinked issued.json (live and dangling)
        let s3_dir = tempfile::tempdir().expect("s3");
        let s3 = LicenseStore::new(s3_dir.path(), vec![]);
        fs::create_dir_all(s3.root_dir()).expect("mkdir");
        symlink(&ext_issued, s3.issued_registry_file()).expect("symlink issued");
        assert_symlink_err(
            s3.read_issued_records().expect_err("symlink issued"),
            "issued",
        );
        fs::remove_file(s3.issued_registry_file()).expect("rm");
        symlink(outside.join("missing.json"), s3.issued_registry_file()).expect("dangling issued");
        assert_symlink_err(
            s3.read_issued_records().expect_err("dangling issued"),
            "dangling issued",
        );

        // 4. Symlinked revoked.json and public_keys.json via read_registry_list / admin_overview
        let s4_dir = tempfile::tempdir().expect("s4");
        let s4 = LicenseStore::new(s4_dir.path(), vec![]);
        fs::create_dir_all(s4.root_dir()).expect("mkdir");
        symlink(&ext_revoked, s4.root_dir().join("revoked.json")).expect("symlink revoked");
        assert_symlink_err(
            s4.read_registry_list("revoked.json")
                .expect_err("symlink revoked"),
            "revoked",
        );
        assert_symlink_err(
            s4.admin_overview(102)
                .expect_err("overview symlink revoked"),
            "overview revoked",
        );

        let s5_dir = tempfile::tempdir().expect("s5");
        let s5 = LicenseStore::new(s5_dir.path(), vec![]);
        fs::create_dir_all(s5.root_dir()).expect("mkdir");
        symlink(&ext_pks, s5.root_dir().join("public_keys.json")).expect("symlink pks");
        assert_symlink_err(
            s5.read_registry_list("public_keys.json")
                .expect_err("symlink pks"),
            "public_keys",
        );
        assert!(matches!(
            s5.admin_overview(102),
            Err(StoreError::Io(ref io)) if io.kind() != std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn admin_reads_reject_oversized_sparse_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        fs::create_dir_all(store.root_dir()).expect("mkdir");
        let oversize = (crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64;

        let make_sparse = |path: PathBuf| {
            let f = fs::File::create(path).expect("create");
            f.set_len(oversize).expect("set_len");
        };
        let assert_too_large = |err: StoreError, label: &str| {
            assert!(
                matches!(
                    err,
                    StoreError::Io(ref io) if io.to_string().contains("exceeds maximum size")
                ),
                "expected TooLarge Io error for {label}, got {err:?}"
            );
        };

        make_sparse(store.issuer_key_file());
        assert_too_large(
            store.read_issuer_key().expect_err("oversized issuer_key"),
            "issuer_key",
        );

        make_sparse(store.issued_registry_file());
        assert_too_large(
            store.read_issued_records().expect_err("oversized issued"),
            "issued",
        );

        make_sparse(store.root_dir().join("revoked.json"));
        assert_too_large(
            store
                .read_registry_list("revoked.json")
                .expect_err("oversized revoked"),
            "revoked",
        );
    }

    #[test]
    fn admin_set_revoked_rejects_unknown_license_id_without_mutating_revoked_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        store.init_issuer_key(false, 100).expect("init issuer");

        assert!(matches!(
            store.admin_set_revoked("lic_nonexistent", true, 101),
            Err(AdminError::InvalidInput(ref msg)) if msg.contains("unknown license_id")
        ));
        assert!(matches!(
            store.admin_set_revoked("lic_nonexistent", false, 101),
            Err(AdminError::InvalidInput(ref msg)) if msg.contains("unknown license_id")
        ));
        assert!(
            !store.root_dir().join("revoked.json").exists(),
            "revoked.json must not be created or mutated for unknown license_id"
        );
    }
}
