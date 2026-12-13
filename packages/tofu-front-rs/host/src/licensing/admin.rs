//! Pure-Rust commercial issuer & zero-code Admin Console backend authority.
//!
//! Stores the operator's Ed25519 signing key (`issuer_key.json`, `0o600`) and
//! issued license ledger (`issued.json`, `0o600`) atomically under
//! `<data_dir>/licensing/`. Private key material is NEVER included in any
//! public API DTO (`IssuerPublicSummary`, `AdminOverview`, `AdminMintResult`).
//!
//! Initializing or rotating an issuer key appends its public key to
//! `<data_dir>/licensing/public_keys.json` so `LicenseStore` immediately trusts
//! both current and historical rotated signing keys without requiring server
//! restarts or manual environment variable edits.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::licensing::crypto::SigningKeypair;
use crate::licensing::model::{
    CommercialTier, LicensePayload, LicenseSubject, LICENSE_PAYLOAD_SCHEMA,
};
use crate::licensing::store::{write_json_atomic, LicenseStore, StoreError};

const ISSUER_KEY_SCHEMA: &str = "tofu.license-issuer-key/v1";
const ISSUED_REGISTRY_SCHEMA: &str = "tofu.license-issued-registry/v1";

static MINT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum AdminError {
    #[error("issuer signing key is not initialized yet; initialize key first")]
    IssuerNotInitialized,
    #[error("invalid mint parameter: {0}")]
    InvalidInput(String),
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
    pub issuer: Option<IssuerPublicSummary>,
    pub trusted_public_keys: Vec<String>,
    pub revoked_ids: Vec<String>,
    pub stats: AdminStats,
    pub issued: Vec<IssuedLicenseRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminMintRequest {
    pub tier: CommercialTier,
    pub owner_prefix: String,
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

fn annual_price_estimate(tier: CommercialTier, seats: u32) -> (u64, u64) {
    match tier {
        CommercialTier::SelfHosted | CommercialTier::Community => (0, 0),
        CommercialTier::Pro => (99, 199),
        CommercialTier::Lab => {
            let extra = seats.saturating_sub(25) as u64;
            (2_900 + extra * 89, 19_800 + extra * 590)
        }
        CommercialTier::Enterprise => (8_900, 58_000),
    }
}

impl LicenseStore {
    fn issuer_key_file(&self) -> PathBuf {
        self.root_dir().join("issuer_key.json")
    }

    fn issued_registry_file(&self) -> PathBuf {
        self.root_dir().join("issued.json")
    }

    fn read_issuer_key(&self) -> Result<Option<StoredIssuerKey>, StoreError> {
        let path = self.issuer_key_file();
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let parsed: StoredIssuerKey = serde_json::from_str(&raw)?;
        Ok(Some(parsed))
    }

    fn read_issued_records(&self) -> Result<Vec<IssuedLicenseRecord>, StoreError> {
        let path = self.issued_registry_file();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&path)?;
        match serde_json::from_str::<StoredIssuedRegistry>(&raw) {
            Ok(reg) => Ok(reg.items),
            Err(_) => Ok(Vec::new()),
        }
    }

    fn read_revoked_list(&self) -> Vec<String> {
        let path = self.root_dir().join("revoked.json");
        if !path.exists() {
            return Vec::new();
        }
        fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    }

    fn append_trusted_public_key(&self, public_key_b64: &str) -> Result<(), StoreError> {
        let path = self.root_dir().join("public_keys.json");
        let mut keys: Vec<String> = if path.exists() {
            fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if !keys.iter().any(|k| k.trim() == public_key_b64) {
            keys.push(public_key_b64.to_owned());
            write_json_atomic(&path, &keys)?;
        }
        Ok(())
    }

    /// Return the operator's commercial admin overview (keys, stats, issued ledger).
    /// Never exposes private key bytes.
    pub fn admin_overview(&self, now_unix: u64) -> Result<AdminOverview, StoreError> {
        let issuer = self.read_issuer_key()?.map(|k| IssuerPublicSummary {
            key_id: k.key_id,
            public_key_b64: k.public_key_b64,
            created_at: k.created_at,
        });
        let trusted_public_keys = self.trusted_public_keys_snapshot();
        let revoked_ids = self.read_revoked_list();
        let revoked_set: HashSet<&str> = revoked_ids.iter().map(String::as_str).collect();

        let mut issued = self.read_issued_records()?;
        let mut active_pro = 0usize;
        let mut active_lab = 0usize;
        let mut active_enterprise = 0usize;
        let mut revoked_count = 0usize;
        let mut estimated_arr_usd = 0u64;
        let mut estimated_arr_cny = 0u64;

        for item in &mut issued {
            item.revoked = revoked_set.contains(item.license_id.as_str());
            let expired = item
                .grace_until
                .or(item.expires_at)
                .is_some_and(|limit| now_unix > limit);
            if item.revoked {
                revoked_count += 1;
            } else if !expired {
                let (usd, cny) = annual_price_estimate(item.tier, item.seats);
                estimated_arr_usd = estimated_arr_usd.saturating_add(usd);
                estimated_arr_cny = estimated_arr_cny.saturating_add(cny);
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
            estimated_arr_usd,
            estimated_arr_cny,
        };

        Ok(AdminOverview {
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
        if !rotate {
            if let Some(existing) = self.read_issuer_key()? {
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
        let stored_key = self
            .read_issuer_key()?
            .ok_or(AdminError::IssuerNotInitialized)?;
        let kp = SigningKeypair::from_pkcs8_b64(&stored_key.private_pkcs8_b64)
            .map_err(|e| AdminError::Crypto(e.to_string()))?;

        let grace_days = req.grace_days.unwrap_or(7).min(90);
        let expires_at = req
            .days
            .filter(|d| *d > 0)
            .map(|d| now_unix.saturating_add(d.saturating_mul(86_400)));
        let grace_until = expires_at.map(|e| e.saturating_add(grace_days.saturating_mul(86_400)));

        let prefix = sanitize_slug(&req.owner_prefix, "customer");
        let display_name = clean_opt(req.display_name, 120);
        let billing_email = clean_opt(req.billing_email, 160);
        let order_ref = clean_opt(req.order_ref, 120);
        let note = clean_opt(req.note, 240);

        let mut minted = Vec::with_capacity(count);
        for idx in 1..=count {
            let seq = MINT_SEQ.fetch_add(1, Ordering::Relaxed);
            let license_id = if count == 1 {
                format!("lic_{}_{now_unix}_{seq}", req.tier.as_str())
            } else {
                format!("lic_{}_{now_unix}_{seq}_{idx:03}", req.tier.as_str())
            };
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
                    tenant_id: None,
                    display_name: display_name.clone(),
                    billing_email: billing_email.clone(),
                },
                tier: req.tier,
                seats,
                max_devices: req.max_devices.or_else(|| req.tier.default_max_devices()),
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
                display_name: display_name.clone(),
                billing_email: billing_email.clone(),
                seats,
                max_devices: payload.max_devices,
                issued_at: now_unix,
                expires_at,
                grace_until,
                order_ref: order_ref.clone(),
                note: note.clone(),
                token,
                revoked: false,
            });
        }

        let mut existing = self.read_issued_records()?;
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
            let mut list = self.read_revoked_list();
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
    fn init_key_mint_activate_revoke_and_restore_end_to_end() {
        let dir = temp_dir("e2e");
        let store = LicenseStore::new(&dir, vec![]);

        // Before init: mint fails closed
        let err = store
            .admin_mint(
                AdminMintRequest {
                    tier: CommercialTier::Pro,
                    owner_prefix: "buyer".to_owned(),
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
                    tier: CommercialTier::Pro,
                    owner_prefix: "earlybird".to_owned(),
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

        // Customer activates minted token immediately without manual env vars
        let first = &minted.minted[0];
        let activated = store
            .activate("1", None, &first.token, 1_700_000_030)
            .expect("activate");
        assert_eq!(activated.report.tier, CommercialTier::Pro);
        assert_eq!(activated.report.status, LicenseStatus::Active);

        // Overview counts ARR and never leaks private key
        let ov = store.admin_overview(1_700_000_040).expect("overview");
        assert_eq!(ov.stats.total_issued, 2);
        assert_eq!(ov.stats.active_pro, 2);
        assert_eq!(ov.stats.estimated_arr_usd, 198);
        assert_eq!(ov.stats.estimated_arr_cny, 398);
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
}
