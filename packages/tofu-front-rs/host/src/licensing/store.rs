//! Owner-scoped atomic license store with exact-invalidation O(1) caching.
//!
//! Performance design (AGENTS.md principle 5 — zero tuning knobs):
//! - Trusted Ed25519 public keys and revocations are parsed once per file
//!   `(mtime, len)` stamp, never re-decoded on hot reads.
//! - Each owner's verified [`EntitlementReport`] is cached by exact
//!   `(owner_file_stamp, config_stamp)` plus the license's exact
//!   `next_transition_unix` boundary (`expires_at` while active, `grace_until`
//!   during grace, or `u64::MAX` when perpetual/community). Hot reads hit
//!   memory in O(1) without disk reads or Ed25519 re-verification, while any
//!   mutation, key rotation, revocation update, or expiry boundary invalidates
//!   immediately and deterministically.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::licensing::crypto::{normalize_tenant, verify_and_evaluate_for_tenant};
use crate::licensing::ledger::{CachedLedger, DeliverableLedgerSummary};
use crate::licensing::model::{
    AccessDecision, CommercialFeature, EntitlementReport, LicenseStatus, LicenseSubject,
};
use crate::licensing::policy::{community_report, self_hosted_report};

static ATOMIC_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("invalid owner identity")]
    InvalidOwner,
    #[error("no trusted signing keys are configured on this server")]
    NoTrustedKeys,
    #[error("license rejected ({status:?}): {detail}")]
    Rejected {
        status: LicenseStatus,
        detail: String,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) exists: bool,
    pub(crate) modified_nanos: u128,
    pub(crate) len: u64,
}

impl FileStamp {
    pub(crate) fn read(path: &Path) -> Self {
        match fs::metadata(path) {
            Ok(meta) => {
                let modified_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                Self {
                    exists: true,
                    modified_nanos,
                    len: meta.len(),
                }
            }
            Err(_) => Self {
                exists: false,
                modified_nanos: 0,
                len: 0,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOwnerLicense {
    schema: String,
    owner_user_id: String,
    token: String,
    activated_at: u64,
}

#[derive(Debug, Clone)]
struct ConfigSnapshot {
    keys_stamp: FileStamp,
    revoked_stamp: FileStamp,
    public_keys: Vec<String>,
    revoked: HashSet<String>,
    revocations_valid: bool,
}

#[derive(Debug, Clone)]
struct CachedOwnerReport {
    owner_stamp: FileStamp,
    keys_stamp: FileStamp,
    revoked_stamp: FileStamp,
    has_stored_license: bool,
    evaluated_at: u64,
    next_transition_unix: u64,
    report: EntitlementReport,
}

#[derive(Debug, Clone)]
pub struct OwnerLicenseSnapshot {
    pub report: EntitlementReport,
    pub has_stored_license: bool,
    pub trusted_keys_configured: usize,
    pub commercial_enforced: bool,
    pub cache_hit: bool,
}

/// Thread-safe, owner-scoped offline license store and O(1) entitlement cache.
pub struct LicenseStore {
    root_dir: PathBuf,
    static_public_keys: Vec<String>,
    config_cache: RwLock<Option<ConfigSnapshot>>,
    owner_cache: RwLock<HashMap<String, CachedOwnerReport>>,
    ledger_cache: RwLock<HashMap<String, CachedLedger>>,
    device_lock: Mutex<()>,
    ledger_lock: Mutex<()>,
    admin_lock: Mutex<()>,
}

impl LicenseStore {
    /// Create a store rooted at `<data_dir>/licensing`.
    pub fn new(data_dir: impl AsRef<Path>, static_public_keys: Vec<String>) -> Self {
        let cleaned = static_public_keys
            .into_iter()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .collect();
        Self {
            root_dir: data_dir.as_ref().join("licensing"),
            static_public_keys: cleaned,
            config_cache: RwLock::new(None),
            owner_cache: RwLock::new(HashMap::new()),
            ledger_cache: RwLock::new(HashMap::new()),
            device_lock: Mutex::new(()),
            ledger_lock: Mutex::new(()),
            admin_lock: Mutex::new(()),
        }
    }

    /// Returns `true` when this deployment carries distribution-configured
    /// commercial verification keys (`TOFU_LICENSE_PUBLIC_KEYS` / static keys).
    ///
    /// Source builds and self-hosted deployments with no distribution key run in
    /// unrestricted `SelfHosted` mode unless an explicit license token is stored.
    pub fn is_commercial_enforced(&self) -> bool {
        !self.static_public_keys.is_empty()
    }

    pub(crate) fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub(crate) fn admin_mutation_lock(&self) -> MutexGuard<'_, ()> {
        self.admin_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn trusted_public_keys_snapshot(&self) -> Vec<String> {
        self.load_config().public_keys
    }

    pub(crate) fn device_mutation_lock(&self) -> MutexGuard<'_, ()> {
        self.device_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn ledger_mutation_lock(&self) -> MutexGuard<'_, ()> {
        self.ledger_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn read_cached_ledger(
        &self,
        owner: &str,
        tenant_id: Option<&str>,
        stamp: FileStamp,
    ) -> Option<DeliverableLedgerSummary> {
        let key = Self::owner_cache_key(owner, normalize_tenant(tenant_id));
        let guard = self.ledger_cache.read().ok()?;
        let entry = guard.get(&key)?;
        if entry.stamp == stamp {
            let mut summary = entry.summary.clone();
            summary.cache_hit = true;
            return Some(summary);
        }
        None
    }

    pub(crate) fn write_cached_ledger(
        &self,
        owner: &str,
        tenant_id: Option<&str>,
        stamp: FileStamp,
        summary: DeliverableLedgerSummary,
    ) {
        let key = Self::owner_cache_key(owner, normalize_tenant(tenant_id));
        if let Ok(mut guard) = self.ledger_cache.write() {
            guard.insert(key, CachedLedger { stamp, summary });
        }
    }

    /// Release keys are embedded at build time and override runtime configuration.
    pub fn from_env(data_dir: impl AsRef<Path>) -> Self {
        Self::new(data_dir, super::distribution::public_keys())
    }

    fn owners_dir(&self) -> PathBuf {
        self.root_dir.join("owners")
    }

    fn public_keys_file(&self) -> PathBuf {
        self.root_dir.join("public_keys.json")
    }

    fn revoked_file(&self) -> PathBuf {
        self.root_dir.join("revoked.json")
    }

    fn owner_file(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<PathBuf, StoreError> {
        let trimmed = validate_owner_id(owner_user_id)?;
        let file_name = format!("{trimmed}.json");
        match normalize_tenant(tenant_id) {
            Some(tenant) => Ok(self
                .root_dir
                .join("tenants")
                .join(tofu_bytes_util::sha256_hex_str(tenant))
                .join(file_name)),
            None => Ok(self.owners_dir().join(file_name)),
        }
    }

    pub(super) fn scoped_owner_file(
        &self,
        bucket: &str,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        ext: &str,
    ) -> Result<PathBuf, StoreError> {
        let trimmed = validate_owner_id(owner_user_id)?;
        let file_name = format!("{trimmed}.{ext}");
        match normalize_tenant(tenant_id) {
            Some(tenant) => Ok(self
                .root_dir
                .join("tenants")
                .join(tofu_bytes_util::sha256_hex_str(tenant))
                .join(bucket)
                .join(file_name)),
            None => Ok(self.root_dir.join(bucket).join(file_name)),
        }
    }

    pub(super) fn owner_cache_key(owner_user_id: &str, normalized_tenant: Option<&str>) -> String {
        format!("{owner_user_id}::{}", normalized_tenant.unwrap_or(""))
    }

    pub(super) fn read_revocations(&self) -> Result<HashSet<String>, StoreError> {
        let ids: Vec<String> = serde_json::from_slice(&fs::read(self.revoked_file())?)?;
        Ok(ids
            .into_iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect())
    }

    fn checked_config(&self) -> Result<ConfigSnapshot, StoreError> {
        let config = self.load_config();
        if self.is_commercial_enforced() && !config.revocations_valid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Cannot read license revocations",
            )
            .into());
        }
        Ok(config)
    }

    fn load_config(&self) -> ConfigSnapshot {
        let keys_path = self.public_keys_file();
        let revoked_path = self.revoked_file();
        let keys_stamp = FileStamp::read(&keys_path);
        let revoked_stamp = FileStamp::read(&revoked_path);

        if let Ok(guard) = self.config_cache.read() {
            if let Some(cached) = guard.as_ref() {
                if cached.keys_stamp == keys_stamp && cached.revoked_stamp == revoked_stamp {
                    return cached.clone();
                }
            }
        }

        let mut public_keys = self.static_public_keys.clone();
        // Commercial distributions only trust the configured issuer set.
        if public_keys.is_empty() && keys_stamp.exists {
            if let Ok(raw) = fs::read_to_string(&keys_path) {
                if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&raw) {
                    for key in parsed {
                        let k = key.trim();
                        if !k.is_empty() && !public_keys.iter().any(|existing| existing == k) {
                            public_keys.push(k.to_owned());
                        }
                    }
                }
            }
        }

        let (revoked, revocations_valid) = match self.read_revocations() {
            Ok(ids) => (ids, true),
            Err(StoreError::Io(e))
                if e.kind() == std::io::ErrorKind::NotFound && !revoked_stamp.exists =>
            {
                (HashSet::new(), true)
            }
            Err(_) => (HashSet::new(), false),
        };
        let snapshot = ConfigSnapshot {
            revocations_valid,
            keys_stamp,
            revoked_stamp,
            public_keys,
            revoked,
        };
        if let Ok(mut guard) = self.config_cache.write() {
            *guard = Some(snapshot.clone());
        }
        snapshot
    }

    fn next_transition(report: &EntitlementReport) -> u64 {
        match report.status {
            LicenseStatus::Active => report.expires_at.unwrap_or(u64::MAX),
            LicenseStatus::GracePeriod => report.grace_until.or(report.expires_at).unwrap_or(0),
            _ => u64::MAX,
        }
    }

    /// Evaluate the owner's current license and feature entitlements.
    ///
    /// Hot path: O(1) in-memory cache hit while file stamps and expiry boundaries
    /// remain unchanged.
    pub fn status(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        now_unix: u64,
    ) -> Result<OwnerLicenseSnapshot, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let normalized_tenant = normalize_tenant(tenant_id);
        let owner_path = self.owner_file(owner, normalized_tenant)?;
        let owner_stamp = FileStamp::read(&owner_path);
        let cfg = self.checked_config()?;
        let cache_key = Self::owner_cache_key(owner, normalized_tenant);

        if let Ok(guard) = self.owner_cache.read() {
            if let Some(entry) = guard.get(&cache_key) {
                if entry.owner_stamp == owner_stamp
                    && entry.keys_stamp == cfg.keys_stamp
                    && entry.revoked_stamp == cfg.revoked_stamp
                    && entry.evaluated_at <= now_unix
                    && entry.report.status != LicenseStatus::Malformed
                    && now_unix < entry.next_transition_unix
                {
                    return Ok(OwnerLicenseSnapshot {
                        report: entry.report.clone(),
                        has_stored_license: entry.has_stored_license,
                        trusted_keys_configured: cfg.public_keys.len(),
                        commercial_enforced: self.is_commercial_enforced(),
                        cache_hit: true,
                    });
                }
            }
        }

        let fallback_subject = LicenseSubject {
            owner_user_id: owner.to_owned(),
            tenant_id: normalized_tenant.map(str::to_owned),
            display_name: None,
            billing_email: None,
        };

        let (stored_token, has_stored_license) = if owner_stamp.exists {
            match fs::read_to_string(&owner_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<StoredOwnerLicense>(&raw).ok())
            {
                Some(stored) if !stored.token.trim().is_empty() => (Some(stored.token), true),
                _ => (None, true),
            }
        } else {
            (None, false)
        };

        let key_refs: Vec<&str> = cfg.public_keys.iter().map(String::as_str).collect();
        let report = match stored_token.as_deref() {
            Some(token) => verify_and_evaluate_for_tenant(
                Some(token),
                &key_refs,
                &cfg.revoked,
                now_unix,
                normalized_tenant,
                fallback_subject,
            ),
            None if has_stored_license => {
                community_report(LicenseStatus::Malformed, fallback_subject)
            }
            None if self.is_commercial_enforced() => {
                community_report(LicenseStatus::CommunityDefault, fallback_subject)
            }
            None => self_hosted_report(fallback_subject),
        };

        let next_transition_unix = Self::next_transition(&report);
        if let Ok(mut guard) = self.owner_cache.write() {
            guard.insert(
                cache_key,
                CachedOwnerReport {
                    evaluated_at: now_unix,
                    owner_stamp,
                    keys_stamp: cfg.keys_stamp,
                    revoked_stamp: cfg.revoked_stamp,
                    has_stored_license,
                    next_transition_unix,
                    report: report.clone(),
                },
            );
        }

        Ok(OwnerLicenseSnapshot {
            report,
            has_stored_license,
            trusted_keys_configured: cfg.public_keys.len(),
            commercial_enforced: self.is_commercial_enforced(),
            cache_hit: false,
        })
    }

    /// O(1) cached check for a single commercial feature.
    pub fn check_feature(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        feature: CommercialFeature,
        now_unix: u64,
    ) -> Result<(OwnerLicenseSnapshot, AccessDecision), StoreError> {
        let snap = self.status(owner_user_id, tenant_id, now_unix)?;
        let decision = snap.report.features.get(&feature).cloned().unwrap_or(
            AccessDecision::RequiresUpgrade {
                required_tier: crate::licensing::model::CommercialTier::Pro,
                reason: "Feature not granted by active license".to_owned(),
            },
        );
        Ok((snap, decision))
    }

    /// Verify and atomically persist a signed offline license token for `owner_user_id`.
    ///
    /// Fails closed before touching disk on malformed, forged, revoked, or expired tokens.
    pub fn activate(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        raw_token: &str,
        now_unix: u64,
    ) -> Result<OwnerLicenseSnapshot, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let normalized_tenant = normalize_tenant(tenant_id);
        let owner_path = self.owner_file(owner, normalized_tenant)?;
        let cfg = self.checked_config()?;
        if cfg.public_keys.is_empty() {
            return Err(StoreError::NoTrustedKeys);
        }

        let trimmed = raw_token.trim();
        let fallback_subject = LicenseSubject {
            owner_user_id: owner.to_owned(),
            tenant_id: normalized_tenant.map(str::to_owned),
            display_name: None,
            billing_email: None,
        };
        let key_refs: Vec<&str> = cfg.public_keys.iter().map(String::as_str).collect();
        let report = verify_and_evaluate_for_tenant(
            Some(trimmed),
            &key_refs,
            &cfg.revoked,
            now_unix,
            normalized_tenant,
            fallback_subject,
        );

        match report.status {
            LicenseStatus::Active | LicenseStatus::GracePeriod => {}
            LicenseStatus::InvalidSignature => {
                return Err(StoreError::Rejected {
                    status: report.status,
                    detail: "License signature could not be verified against trusted signing keys"
                        .to_owned(),
                });
            }
            LicenseStatus::Expired => {
                return Err(StoreError::Rejected {
                    status: report.status,
                    detail: "License has expired past its grace window".to_owned(),
                });
            }
            LicenseStatus::Revoked => {
                return Err(StoreError::Rejected {
                    status: report.status,
                    detail: "License has been revoked".to_owned(),
                });
            }
            status => {
                return Err(StoreError::Rejected {
                    status,
                    detail: "License token format, payload, or tenant binding is invalid"
                        .to_owned(),
                });
            }
        }

        let record = StoredOwnerLicense {
            schema: "tofu.stored-license/v1".to_owned(),
            owner_user_id: owner.to_owned(),
            token: trimmed.to_owned(),
            activated_at: now_unix,
        };
        write_json_atomic(&owner_path, &record)?;

        let owner_stamp = FileStamp::read(&owner_path);
        let cache_key = Self::owner_cache_key(owner, normalized_tenant);
        let next_transition_unix = Self::next_transition(&report);
        if let Ok(mut guard) = self.owner_cache.write() {
            guard.insert(
                cache_key,
                CachedOwnerReport {
                    evaluated_at: now_unix,
                    owner_stamp,
                    keys_stamp: cfg.keys_stamp,
                    revoked_stamp: cfg.revoked_stamp,
                    has_stored_license: true,
                    next_transition_unix,
                    report: report.clone(),
                },
            );
        }

        Ok(OwnerLicenseSnapshot {
            report,
            has_stored_license: true,
            trusted_keys_configured: cfg.public_keys.len(),
            commercial_enforced: self.is_commercial_enforced(),
            cache_hit: false,
        })
    }

    /// Remove any stored license for `owner_user_id` and return the Community default snapshot.
    pub fn deactivate(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<OwnerLicenseSnapshot, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let normalized_tenant = normalize_tenant(tenant_id);
        let owner_path = self.owner_file(owner, normalized_tenant)?;
        match fs::remove_file(&owner_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::Io(err)),
        }
        let cache_key = Self::owner_cache_key(owner, normalized_tenant);
        if let Ok(mut guard) = self.owner_cache.write() {
            guard.remove(&cache_key);
        }
        self.status(owner, normalized_tenant, 0)
    }
}

pub(crate) fn validate_owner_id(owner_user_id: &str) -> Result<&str, StoreError> {
    let trimmed = owner_user_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(StoreError::InvalidOwner);
    }
    Ok(trimmed)
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), StoreError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let seq = ATOMIC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)?;
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::licensing::crypto::SigningKeypair;
    use crate::licensing::model::{CommercialTier, LicensePayload, LICENSE_PAYLOAD_SCHEMA};

    fn temp_dir(label: &str) -> PathBuf {
        let seq = ATOMIC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-licensing-store-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn make_token(
        kp: &SigningKeypair,
        tier: CommercialTier,
        owner: &str,
        issued: u64,
        expires: Option<u64>,
        grace: Option<u64>,
    ) -> String {
        kp.sign_license(&LicensePayload {
            schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
            license_id: format!("lic_{owner}_{issued}"),
            issuer: "tofu.studio".to_owned(),
            subject: LicenseSubject::personal(owner),
            tier,
            seats: if tier == CommercialTier::Lab { 20 } else { 1 },
            max_devices: None,
            issued_at: issued,
            expires_at: expires,
            grace_until: grace,
            extra_features: vec![],
            denied_features: vec![],
            order_ref: Some("ord_1".to_owned()),
        })
        .expect("sign")
    }

    #[test]
    fn cached_activation_cannot_survive_clock_rollback_or_invalid_revocations() {
        let dir = tempfile::tempdir().unwrap();
        let kp = SigningKeypair::generate().unwrap();
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        let token = make_token(&kp, CommercialTier::Pro, "1", 1000, Some(2000), None);
        assert!(store.activate("1", None, &token, 999).is_err());
        store.activate("1", None, &token, 1050).unwrap();
        assert_eq!(
            store.status("1", None, 999).unwrap().report.tier,
            CommercialTier::Community
        );
        assert_eq!(
            store.status("1", None, 1000).unwrap().report.status,
            LicenseStatus::Active
        );
        std::fs::write(store.revoked_file(), "{bad").unwrap();
        assert!(store.status("1", None, 1001).is_err());
        assert!(store.activate("1", None, &token, 1001).is_err());
    }

    #[test]
    fn subscription_expiry_is_exclusive_even_on_a_hot_cache() {
        let dir = tempfile::tempdir().unwrap();
        let kp = SigningKeypair::generate().unwrap();
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        for grace in [None, Some(2000), Some(2010)] {
            let token = make_token(&kp, CommercialTier::Pro, "1", 1000, Some(2000), grace);
            store.activate("1", None, &token, 1999).unwrap();
            let at_end = store.status("1", None, 2000).unwrap();
            if grace == Some(2010) {
                assert_eq!(at_end.report.status, LicenseStatus::GracePeriod);
            } else {
                assert_eq!(at_end.report.status, LicenseStatus::Expired);
            }
            let end = grace.unwrap_or(2000);
            let lapsed = store.status("1", None, end).unwrap();
            assert_eq!(lapsed.report.status, LicenseStatus::Expired);
            assert_eq!(lapsed.report.tier, CommercialTier::Community);
            assert!(store.activate("1", None, &token, end).is_err());
        }
    }

    #[test]
    fn activate_cache_hit_owner_isolation_and_deactivate() {
        let dir = temp_dir("lifecycle");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(&dir, vec![kp.public_key_b64()]);

        // Default community
        let s0 = store.status("1", None, 1_700_000_000).expect("status");
        assert_eq!(s0.report.tier, CommercialTier::Community);
        assert!(!s0.has_stored_license);
        assert!(!s0.cache_hit);

        // Second read is O(1) cache hit
        let s1 = store.status("1", None, 1_700_000_010).expect("cached");
        assert!(s1.cache_hit);

        // Activate Pro for owner 1
        let tok = make_token(
            &kp,
            CommercialTier::Pro,
            "1",
            1_700_000_000,
            Some(1_700_086_400),
            Some(1_700_172_800),
        );
        let act = store
            .activate("1", None, &tok, 1_700_000_100)
            .expect("activate");
        assert_eq!(act.report.tier, CommercialTier::Pro);
        assert!(act.has_stored_license);

        // Hot check for owner 1 hits cache and allows clean export
        let (snap, dec) = store
            .check_feature(
                "1",
                None,
                CommercialFeature::PaperStudioCleanExport,
                1_700_000_200,
            )
            .expect("check");
        assert!(snap.cache_hit);
        assert!(dec.is_allowed());

        // Owner 2 stays isolated on Community
        let other = store.status("2", None, 1_700_000_200).expect("owner 2");
        assert_eq!(other.report.tier, CommercialTier::Community);
        assert!(!other.has_stored_license);

        // Crossing expires_at invalidates cache and enters GracePeriod cleanly
        let grace = store.status("1", None, 1_700_090_000).expect("grace");
        assert!(!grace.cache_hit);
        assert_eq!(grace.report.status, LicenseStatus::GracePeriod);
        assert_eq!(grace.report.tier, CommercialTier::Pro);

        // Crossing grace_until fails closed to Community
        let expired = store.status("1", None, 1_700_200_000).expect("expired");
        assert!(!expired.cache_hit);
        assert_eq!(expired.report.status, LicenseStatus::Expired);
        assert_eq!(expired.report.tier, CommercialTier::Community);

        // Deactivate clears stored license
        let reset = store.deactivate("1", None).expect("deactivate");
        assert_eq!(reset.report.tier, CommercialTier::Community);
        assert_eq!(reset.report.status, LicenseStatus::CommunityDefault);
        assert!(!reset.has_stored_license);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn activate_rejects_forged_token_without_mutating_disk() {
        let dir = temp_dir("reject");
        let kp = SigningKeypair::generate().expect("keygen");
        let attacker = SigningKeypair::generate().expect("attacker");
        let store = LicenseStore::new(&dir, vec![kp.public_key_b64()]);

        let forged = make_token(
            &attacker,
            CommercialTier::Enterprise,
            "1",
            1_700_000_000,
            None,
            None,
        );
        let err = store
            .activate("1", None, &forged, 1_700_000_100)
            .expect_err("forged token must fail");
        assert!(matches!(
            err,
            StoreError::Rejected {
                status: LicenseStatus::InvalidSignature,
                ..
            }
        ));
        let after = store.status("1", None, 1_700_000_200).expect("status");
        assert!(!after.has_stored_license);
        assert_eq!(after.report.tier, CommercialTier::Community);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn self_hosted_source_build_runs_unrestricted_even_after_issuer_init() {
        let dir = temp_dir("self_hosted");
        let store = LicenseStore::new(&dir, vec![]);
        assert!(!store.is_commercial_enforced());

        // Without distribution enforcement keys, owner runs unrestricted SelfHosted
        let s0 = store.status("1", None, 1_700_000_000).expect("status");
        assert_eq!(s0.report.tier, CommercialTier::SelfHosted);
        assert_eq!(s0.report.status, LicenseStatus::SelfHosted);
        assert_eq!(s0.report.max_devices, None);
        assert!(!s0.commercial_enforced);
        assert!(!s0.has_stored_license);
        assert!(s0.report.features.values().all(AccessDecision::is_allowed));

        // Unlimited device registration works without hitting Community's 1-device cap
        let d1 = store
            .register_device("1", None, "ws-1", "Mac Studio", "macOS", 1_700_000_010)
            .expect("device 1");
        assert_eq!(d1.max_devices, None);
        let d2 = store
            .register_device("1", None, "ws-2", "Linux GPU", "Linux", 1_700_000_020)
            .expect("device 2");
        assert_eq!(d2.used_devices, 2);

        // Export gate allows clean export directly (no Community preview nag)
        let export = store
            .evaluate_export_gate(
                "1",
                None,
                crate::licensing::ledger::DeliverableKind::PaperPdf,
                "Author Manuscript",
                Some(10),
                1_700_000_030,
            )
            .expect("export gate");
        assert!(export.allowed);
        assert_eq!(export.tier, CommercialTier::SelfHosted);

        // Initializing the local /admin issuer key writes public_keys.json, yet
        // the owner's own workspace remains unrestricted SelfHosted
        store
            .init_issuer_key(false, 1_700_000_040)
            .expect("init issuer");
        let after_init = store.status("1", None, 1_700_000_050).expect("after init");
        assert_eq!(after_init.report.tier, CommercialTier::SelfHosted);
        assert_eq!(after_init.report.status, LicenseStatus::SelfHosted);
        assert_eq!(after_init.trusted_keys_configured, 1);

        // Owner can still test activating a minted token and cleanly deactivate back to SelfHosted
        let minted = store
            .admin_mint(
                crate::licensing::admin::AdminMintRequest {
                    payment: None,
                    payment_source: Default::default(),
                    tier: CommercialTier::Pro,
                    owner_prefix: "test_pro".to_owned(),
                    tenant_id: None,
                    display_name: None,
                    billing_email: None,
                    seats: Some(1),
                    max_devices: Some(5),
                    days: Some(30),
                    grace_days: Some(7),
                    order_ref: None,
                    note: None,
                    count: Some(1),
                },
                1_700_000_060,
            )
            .expect("mint");
        let activated = store
            .activate("1", None, &minted.minted[0].token, 1_700_000_070)
            .expect("activate");
        assert_eq!(activated.report.tier, CommercialTier::Pro);
        assert_eq!(activated.report.status, LicenseStatus::Active);

        let reset = store.deactivate("1", None).expect("deactivate");
        assert_eq!(reset.report.tier, CommercialTier::SelfHosted);
        assert_eq!(reset.report.status, LicenseStatus::SelfHosted);
        assert!(!reset.has_stored_license);

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_tenant_token(
        kp: &SigningKeypair,
        tier: CommercialTier,
        owner: &str,
        tenant_id: Option<&str>,
    ) -> String {
        kp.sign_license(&LicensePayload {
            schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
            license_id: format!("lic_{}_{}", owner, tenant_id.unwrap_or("personal")),
            issuer: "tofu.studio".to_owned(),
            subject: LicenseSubject {
                owner_user_id: owner.to_owned(),
                tenant_id: tenant_id.map(str::to_owned),
                display_name: None,
                billing_email: None,
            },
            tier,
            seats: if tier == CommercialTier::Lab { 20 } else { 1 },
            max_devices: None,
            issued_at: 1_700_000_000,
            expires_at: Some(1_800_000_000),
            grace_until: None,
            extra_features: vec![],
            denied_features: vec![],
            order_ref: Some("ord_tenant".to_owned()),
        })
        .expect("sign")
    }

    #[test]
    fn store_enforces_tenant_binding_and_isolates_persistence_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        let now = 1_710_000_000;

        let personal_tok = make_tenant_token(&kp, CommercialTier::Pro, "1", None);
        let acme_tok = make_tenant_token(&kp, CommercialTier::Lab, "1", Some("acme"));
        let globex_tok = make_tenant_token(&kp, CommercialTier::Enterprise, "1", Some("globex"));
        let other_tok = make_tenant_token(&kp, CommercialTier::Pro, "1", Some("other"));

        // Cross-tenant and personal/tenant mismatches fail closed without writing to disk.
        assert!(matches!(
            store.activate("1", Some("acme"), &other_tok, now),
            Err(StoreError::Rejected {
                status: LicenseStatus::Malformed,
                ..
            })
        ));
        assert!(matches!(
            store.activate("1", Some("acme"), &personal_tok, now),
            Err(StoreError::Rejected {
                status: LicenseStatus::Malformed,
                ..
            })
        ));
        for personal_caller in [None, Some(""), Some("   ")] {
            assert!(matches!(
                store.activate("1", personal_caller, &acme_tok, now),
                Err(StoreError::Rejected {
                    status: LicenseStatus::Malformed,
                    ..
                })
            ));
        }

        let legacy_path = dir.path().join("licensing").join("owners").join("1.json");
        let acme_path = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("acme"))
            .join("1.json");
        let globex_path = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("globex"))
            .join("1.json");
        assert!(!legacy_path.exists());
        assert!(!acme_path.exists());
        assert!(!globex_path.exists());

        // Same owner_user_id across personal, acme, and globex persists to distinct files.
        let p_act = store
            .activate("1", Some(""), &personal_tok, now)
            .expect("personal activate");
        assert_eq!(p_act.report.tier, CommercialTier::Pro);
        assert!(legacy_path.exists());

        let a_act = store
            .activate("1", Some("acme"), &acme_tok, now)
            .expect("acme activate");
        assert_eq!(a_act.report.tier, CommercialTier::Lab);
        assert!(acme_path.exists());

        let g_act = store
            .activate("1", Some("globex"), &globex_tok, now)
            .expect("globex activate");
        assert_eq!(g_act.report.tier, CommercialTier::Enterprise);
        assert!(globex_path.exists());

        // Each caller reads only its own license; blank tenant maps to personal legacy file.
        assert_eq!(
            store.status("1", None, now + 1).expect("p").report.tier,
            CommercialTier::Pro
        );
        assert_eq!(
            store
                .status("1", Some(""), now + 2)
                .expect("p2")
                .report
                .tier,
            CommercialTier::Pro
        );
        assert_eq!(
            store
                .status("1", Some(" acme "), now + 3)
                .expect("a")
                .report
                .tier,
            CommercialTier::Lab
        );
        let g_snap = store.status("1", Some("globex"), now + 4).expect("g");
        assert_eq!(g_snap.report.tier, CommercialTier::Enterprise);
        assert!(g_snap.cache_hit);

        // Deactivating one tenant does not remove or evict the other tenant or personal license.
        let a_reset = store
            .deactivate("1", Some("acme"))
            .expect("deactivate acme");
        assert_eq!(a_reset.report.tier, CommercialTier::Community);
        assert!(!acme_path.exists());
        assert!(globex_path.exists());
        assert!(legacy_path.exists());
        let g_after = store.status("1", Some("globex"), now + 5).expect("g after");
        assert_eq!(g_after.report.tier, CommercialTier::Enterprise);
        assert!(g_after.cache_hit);
        assert_eq!(
            store
                .status("1", None, now + 5)
                .expect("p after")
                .report
                .tier,
            CommercialTier::Pro
        );

        // Tampered on-disk file holding a wrong-tenant token fails closed in status().
        let wrong_record = StoredOwnerLicense {
            schema: "tofu.stored-license/v1".to_owned(),
            owner_user_id: "1".to_owned(),
            token: other_tok.clone(),
            activated_at: now,
        };
        write_json_atomic(&acme_path, &wrong_record).expect("write tampered tenant file");
        let a_bad = store.status("1", Some("acme"), now + 6).expect("acme bad");
        assert_eq!(a_bad.report.tier, CommercialTier::Community);
        assert_eq!(a_bad.report.status, LicenseStatus::Malformed);
        assert_eq!(a_bad.report.subject.tenant_id.as_deref(), Some("acme"));
        assert!(a_bad.report.license_id.is_none());

        let tenant_in_personal = StoredOwnerLicense {
            schema: "tofu.stored-license/v1".to_owned(),
            owner_user_id: "1".to_owned(),
            token: acme_tok,
            activated_at: now,
        };
        write_json_atomic(&legacy_path, &tenant_in_personal).expect("write tenant token to legacy");
        let p_bad = store.status("1", None, now + 7).expect("personal bad");
        assert_eq!(p_bad.report.tier, CommercialTier::Community);
        assert_eq!(p_bad.report.status, LicenseStatus::Malformed);
        assert_eq!(p_bad.report.subject.tenant_id, None);
    }

    #[test]
    fn store_hashes_traversal_like_tenant_id_inside_tenants_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        let raw_tenant = "../../escape/tenant";
        let tok = make_tenant_token(&kp, CommercialTier::Pro, "1", Some(raw_tenant));
        let act = store
            .activate("1", Some(raw_tenant), &tok, 1_710_000_000)
            .expect("activate");
        assert_eq!(act.report.tier, CommercialTier::Pro);
        let expected = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str(raw_tenant))
            .join("1.json");
        assert!(expected.exists());
        assert!(!dir
            .path()
            .join("licensing")
            .join("owners")
            .join("1.json")
            .exists());
    }
}
