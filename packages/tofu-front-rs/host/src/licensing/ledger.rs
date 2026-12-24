//! Pure-Rust commercial deliverable export gate, append-only provenance ledger,
//! O(1) exact-invalidation summary cache, and machine-verifiable Studio
//! Provenance Certificate generator.
//!
//! Uses `ring::digest::SHA256` directly (zero additional dependencies).

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::licensing::crypto::normalize_tenant;
use crate::licensing::model::{AccessDecision, CommercialFeature, CommercialTier, LicenseStatus};
use crate::licensing::store::{
    map_bounded_read_error, validate_owner_id, FileStamp, LicenseStore, StoreError,
};
use crate::routes::database_panel::{open_regular_nofollow, BoundedReadError};

pub const STUDIO_CERTIFICATE_SCHEMA: &str = "tofu.studio-certificate/v1";
const RECENT_RECEIPT_LIMIT: usize = 12;

static RECEIPT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverableKind {
    PaperPdf,
    PdfTranslation,
    SlidesPptx,
    MotionVideo,
    ReportBundle,
}

impl DeliverableKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PaperPdf => "paper_pdf",
            Self::PdfTranslation => "pdf_translation",
            Self::SlidesPptx => "slides_pptx",
            Self::MotionVideo => "motion_video",
            Self::ReportBundle => "report_bundle",
        }
    }

    pub const fn default_feature(self) -> CommercialFeature {
        match self {
            Self::PaperPdf | Self::ReportBundle => CommercialFeature::PaperStudioCleanExport,
            Self::PdfTranslation => CommercialFeature::PdfRelayoutFullExport,
            Self::SlidesPptx => CommercialFeature::SlidesMorphCleanExport,
            Self::MotionVideo => CommercialFeature::MotionVideoHdExport,
        }
    }
}

impl FromStr for DeliverableKind {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "paper_pdf" | "paper" => Ok(Self::PaperPdf),
            "pdf_translation" | "pdf_relayout" | "pdf" => Ok(Self::PdfTranslation),
            "slides_pptx" | "slides" | "pptx" => Ok(Self::SlidesPptx),
            "motion_video" | "video" | "motion" => Ok(Self::MotionVideo),
            "report_bundle" | "report" => Ok(Self::ReportBundle),
            _ => Err("unknown deliverable kind"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportMode {
    CleanExport,
    PreviewOnly,
    RequiresUpgrade,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliverableReceipt {
    pub receipt_id: String,
    pub owner_user_id: String,
    pub feature: CommercialFeature,
    pub kind: DeliverableKind,
    pub title: String,
    pub mode: ExportMode,
    pub tier: CommercialTier,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    pub created_at: u64,
    pub receipt_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliverableLedgerSummary {
    pub owner_user_id: String,
    pub total_exports: u64,
    pub clean_exports: u64,
    pub preview_exports: u64,
    pub upgrade_prompts: u64,
    pub by_kind: BTreeMap<String, u64>,
    pub recent: Vec<DeliverableReceipt>,
    #[serde(skip_serializing)]
    pub cache_hit: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedLedger {
    pub stamp: FileStamp,
    pub summary: DeliverableLedgerSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportGateEvaluation {
    pub feature: CommercialFeature,
    pub kind: DeliverableKind,
    pub tier: CommercialTier,
    pub status: LicenseStatus,
    pub allowed: bool,
    pub mode: ExportMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watermark_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_tier: Option<CommercialTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub receipt: DeliverableReceipt,
    pub ledger: DeliverableLedgerSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioCertificate {
    pub schema: String,
    pub issued_at: u64,
    pub owner_user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub tier: CommercialTier,
    pub status: LicenseStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    pub seats: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_devices: Option<u32>,
    pub used_devices: usize,
    pub total_verified_deliverables: u64,
    pub clean_exports: u64,
    pub preview_exports: u64,
    pub certificate_sha256: String,
}

use tofu_bytes_util::sha256_hex_str as sha256_hex;

fn open_ledger_append_nofollow(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            path,
            OFlags::CREATE
                | OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|err| match err {
            rustix::io::Errno::LOOP => std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "deliverable ledger must not be a symlink",
            ),
            rustix::io::Errno::ISDIR | rustix::io::Errno::NXIO => std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "deliverable ledger must be a regular file",
            ),
            other => other.into(),
        })?;
        fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "deliverable ledger must not be a symlink",
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "deliverable ledger must be a regular file",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "deliverable ledger must be a regular file",
        ));
    }
    Ok(file)
}

fn sanitize_title(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    if cleaned.is_empty() {
        "Untitled Deliverable".to_owned()
    } else {
        cleaned
    }
}

impl LicenseStore {
    fn ledger_file(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<PathBuf, StoreError> {
        self.scoped_owner_file("ledger", owner_user_id, tenant_id, "jsonl")
    }

    /// Read the owner's deliverable ledger summary in O(1) from memory while the
    /// owner's append-only ledger file stamp is unchanged.
    pub fn ledger_summary(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<DeliverableLedgerSummary, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let normalized_tenant = normalize_tenant(tenant_id);
        let path = self.ledger_file(owner, normalized_tenant)?;
        let stamp = FileStamp::read(&path);

        if let Some(cached) = self.read_cached_ledger(owner, normalized_tenant, stamp) {
            return Ok(cached);
        }

        let mut summary = DeliverableLedgerSummary {
            owner_user_id: owner.to_owned(),
            total_exports: 0,
            clean_exports: 0,
            preview_exports: 0,
            upgrade_prompts: 0,
            by_kind: BTreeMap::new(),
            recent: Vec::new(),
            cache_hit: false,
        };

        let mut cacheable = true;
        match open_regular_nofollow(&path) {
            Ok(file) => {
                if !stamp.is_regular() {
                    cacheable = false;
                }
                let max_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES;
                let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
                let meta = file.metadata()?;
                if meta.len() > max_u64 {
                    return Err(map_bounded_read_error(
                        BoundedReadError::TooLarge { limit: max_bytes },
                        "deliverable ledger",
                    ));
                }
                let mut reader = BufReader::new(file.take(max_u64.saturating_add(1)));
                let mut line_buf = Vec::new();
                let mut total_bytes: usize = 0;
                loop {
                    line_buf.clear();
                    let remaining = max_bytes.saturating_sub(total_bytes).saturating_add(1);
                    let read = reader
                        .by_ref()
                        .take(u64::try_from(remaining).unwrap_or(u64::MAX))
                        .read_until(b'\n', &mut line_buf)?;
                    if read == 0 {
                        break;
                    }
                    total_bytes = total_bytes.saturating_add(read);
                    if total_bytes > max_bytes {
                        return Err(map_bounded_read_error(
                            BoundedReadError::TooLarge { limit: max_bytes },
                            "deliverable ledger",
                        ));
                    }
                    let Ok(text) = std::str::from_utf8(&line_buf) else {
                        continue;
                    };
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(receipt) = serde_json::from_str::<DeliverableReceipt>(trimmed) else {
                        continue;
                    };
                    summary.total_exports += 1;
                    match receipt.mode {
                        ExportMode::CleanExport => summary.clean_exports += 1,
                        ExportMode::PreviewOnly => summary.preview_exports += 1,
                        ExportMode::RequiresUpgrade => summary.upgrade_prompts += 1,
                    }
                    *summary
                        .by_kind
                        .entry(receipt.kind.as_str().to_owned())
                        .or_insert(0) += 1;
                    summary.recent.push(receipt);
                    if summary.recent.len() > RECENT_RECEIPT_LIMIT {
                        summary.recent.remove(0);
                    }
                }
                summary.recent.reverse();
            }
            Err(BoundedReadError::NotFound) if stamp.is_missing() => {}
            Err(err) => return Err(map_bounded_read_error(err, "deliverable ledger")),
        }

        if cacheable {
            self.write_cached_ledger(owner, normalized_tenant, stamp, summary.clone());
        }
        Ok(summary)
    }

    /// Evaluate the owner's commercial entitlement for a deliverable export and
    /// atomically append a tamper-evident SHA-256 provenance receipt to the
    /// owner's ledger.
    pub fn evaluate_export_gate(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        kind: DeliverableKind,
        title: &str,
        pages: Option<u32>,
        now_unix: u64,
    ) -> Result<ExportGateEvaluation, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let normalized_tenant = normalize_tenant(tenant_id);
        let feature = kind.default_feature();
        let (snap, decision) = self.check_feature(owner, normalized_tenant, feature, now_unix)?;
        let clean_title = sanitize_title(title);

        let (allowed, mode, preview_limit, watermark_text, upgrade_tier, reason) = match decision {
            AccessDecision::Allowed => (true, ExportMode::CleanExport, None, None, None, None),
            AccessDecision::PreviewOnly {
                preview_limit,
                upgrade_tier,
                reason,
            } => (
                false,
                ExportMode::PreviewOnly,
                Some(preview_limit),
                Some("ToFu Studio Community Preview — Upgrade to Pro for clean export".to_owned()),
                Some(upgrade_tier),
                Some(reason),
            ),
            AccessDecision::RequiresUpgrade {
                required_tier,
                reason,
            } => (
                false,
                ExportMode::RequiresUpgrade,
                None,
                None,
                Some(required_tier),
                Some(reason),
            ),
        };

        let seq = RECEIPT_SEQ.fetch_add(1, Ordering::Relaxed);
        let rand_hex = crate::routes::random_hex(8).map_err(|msg| {
            std::io::Error::other(format!("failed generating receipt randomness: {msg}"))
        })?;
        let receipt_id = format!("rcpt_{now_unix}_{seq}_{rand_hex}");
        let digest_input = format!(
            "tofu.deliverable.v1|{receipt_id}|{owner}|{}|{}|{clean_title}|{}|{:?}|{now_unix}",
            feature.as_str(),
            kind.as_str(),
            snap.report.tier.as_str(),
            pages
        );
        let receipt_sha256 = sha256_hex(&digest_input);

        let receipt = DeliverableReceipt {
            receipt_id,
            owner_user_id: owner.to_owned(),
            feature,
            kind,
            title: clean_title,
            mode,
            tier: snap.report.tier,
            pages,
            created_at: now_unix,
            receipt_sha256,
        };

        let path = self.ledger_file(owner, normalized_tenant)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        {
            let _lock = self.ledger_mutation_lock();
            let mut file = open_ledger_append_nofollow(&path)?;
            let mut line = serde_json::to_string(&receipt)?;
            line.push('\n');
            file.write_all(line.as_bytes())?;
            file.sync_all()?;
        }

        // Exact file-stamp invalidation automatically refreshes summary
        let ledger = self.ledger_summary(owner, normalized_tenant)?;
        Ok(ExportGateEvaluation {
            feature,
            kind,
            tier: snap.report.tier,
            status: snap.report.status,
            allowed,
            mode,
            preview_limit,
            watermark_text,
            upgrade_tier,
            reason,
            receipt,
            ledger,
        })
    }

    /// Mint a machine-verifiable Studio Provenance & Edition Certificate for
    /// `owner_user_id`, combining active license identity, device seats, and
    /// verified deliverable ledger counts into a deterministic SHA-256 digest.
    pub fn studio_certificate(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        now_unix: u64,
    ) -> Result<StudioCertificate, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let snap = self.status(owner, tenant_id, now_unix)?;
        let devices = self.list_devices(owner, tenant_id, now_unix)?;
        let ledger = self.ledger_summary(owner, tenant_id)?;

        let canonical = format!(
            "{STUDIO_CERTIFICATE_SCHEMA}|{owner}|{}|{}|{}|{}|{}|{}|{}|{}",
            snap.report.subject.tenant_id.as_deref().unwrap_or(""),
            snap.report.tier.as_str(),
            snap.report
                .license_id
                .as_deref()
                .unwrap_or(snap.report.tier.as_str()),
            snap.report.key_id.as_deref().unwrap_or("unsigned"),
            devices.used_devices,
            ledger.total_exports,
            ledger.clean_exports,
            ledger.preview_exports
        );
        let certificate_sha256 = sha256_hex(&canonical);

        Ok(StudioCertificate {
            schema: STUDIO_CERTIFICATE_SCHEMA.to_owned(),
            issued_at: now_unix,
            owner_user_id: owner.to_owned(),
            tenant_id: snap.report.subject.tenant_id,
            tier: snap.report.tier,
            status: snap.report.status,
            license_id: snap.report.license_id,
            key_id: snap.report.key_id,
            seats: snap.report.seats,
            max_devices: snap.report.max_devices,
            used_devices: devices.used_devices,
            total_verified_deliverables: ledger.total_exports,
            clean_exports: ledger.clean_exports,
            preview_exports: ledger.preview_exports,
            certificate_sha256,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::licensing::crypto::SigningKeypair;
    use crate::licensing::model::{LicensePayload, LicenseSubject, LICENSE_PAYLOAD_SCHEMA};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-licensing-ledger-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn export_gate_records_ledger_uses_o1_cache_and_mints_certificate() {
        let dir = temp_dir("gate");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(&dir, vec![kp.public_key_b64()]);

        // Community export -> preview_only + receipt recorded
        let prev = store
            .evaluate_export_gate(
                "1",
                None,
                DeliverableKind::PdfTranslation,
                "Attention Is All You Need (ZH)",
                Some(15),
                1_700_000_000,
            )
            .expect("community gate");
        assert!(!prev.allowed);
        assert_eq!(prev.mode, ExportMode::PreviewOnly);
        assert!(prev.watermark_text.is_some());
        assert_eq!(prev.receipt.receipt_sha256.len(), 64);
        assert_eq!(prev.ledger.total_exports, 1);
        assert_eq!(prev.ledger.preview_exports, 1);
        assert_eq!(prev.ledger.clean_exports, 0);

        // Hot ledger read hits O(1) cache
        let cached = store.ledger_summary("1", None).expect("cached ledger");
        assert!(cached.cache_hit);
        assert_eq!(cached.total_exports, 1);

        // Activate Pro -> clean_export allowed + invalidates ledger cache
        let tok = kp
            .sign_license(&LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
                license_id: "lic_pro_ledger".to_owned(),
                issuer: "tofu.studio".to_owned(),
                subject: LicenseSubject::personal("1"),
                tier: CommercialTier::Pro,
                seats: 1,
                max_devices: Some(5),
                issued_at: 1_700_000_000,
                expires_at: None,
                grace_until: None,
                extra_features: vec![],
                denied_features: vec![],
                order_ref: None,
            })
            .expect("sign");
        store
            .activate("1", None, &tok, 1_700_000_010)
            .expect("activate");

        let clean = store
            .evaluate_export_gate(
                "1",
                None,
                DeliverableKind::SlidesPptx,
                "NeurIPS Oral Deck",
                Some(24),
                1_700_000_020,
            )
            .expect("pro gate");
        assert!(clean.allowed);
        assert_eq!(clean.mode, ExportMode::CleanExport);
        assert!(clean.watermark_text.is_none());
        assert_eq!(clean.ledger.total_exports, 2);
        assert_eq!(clean.ledger.clean_exports, 1);
        assert_eq!(clean.ledger.preview_exports, 1);
        assert_eq!(clean.ledger.recent[0].title, "NeurIPS Oral Deck");

        let cert = store
            .studio_certificate("1", None, 1_700_000_030)
            .expect("cert");
        assert_eq!(cert.tier, CommercialTier::Pro);
        assert_eq!(cert.total_verified_deliverables, 2);
        assert_eq!(cert.clean_exports, 1);
        assert_eq!(cert.certificate_sha256.len(), 64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_files_and_cache_are_isolated_across_tenants_and_personal_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        let now = 1_710_000_000;

        // Distinct scopes do not share cache entries even when their missing FileStamp matches.
        let empty_a = store
            .ledger_summary("1", Some("tenant-a"))
            .expect("empty tenant-a");
        assert!(!empty_a.cache_hit);
        assert_eq!(empty_a.total_exports, 0);
        let empty_b = store
            .ledger_summary("1", Some("tenant-b"))
            .expect("empty tenant-b");
        assert!(!empty_b.cache_hit);
        let empty_p = store.ledger_summary("1", None).expect("empty personal");
        assert!(!empty_p.cache_hit);
        assert!(
            store
                .ledger_summary("1", Some(" tenant-a "))
                .expect("trimmed tenant-a cache hit")
                .cache_hit
        );
        assert!(
            store
                .ledger_summary("1", Some(""))
                .expect("blank personal cache hit")
                .cache_hit
        );

        let personal = store
            .evaluate_export_gate(
                "1",
                None,
                DeliverableKind::PaperPdf,
                "Personal Paper",
                Some(8),
                now,
            )
            .expect("personal export");
        assert_eq!(personal.ledger.total_exports, 1);
        assert_eq!(personal.ledger.recent[0].title, "Personal Paper");

        let tenant_a = store
            .evaluate_export_gate(
                "1",
                Some("tenant-a"),
                DeliverableKind::PaperPdf,
                "Tenant A Paper",
                Some(8),
                now + 1,
            )
            .expect("tenant-a export");
        assert_eq!(tenant_a.ledger.total_exports, 1);
        assert_eq!(tenant_a.ledger.recent[0].title, "Tenant A Paper");

        let tenant_b = store
            .evaluate_export_gate(
                "1",
                Some("tenant-b"),
                DeliverableKind::PaperPdf,
                "Tenant B Paper",
                Some(8),
                now + 2,
            )
            .expect("tenant-b export");
        assert_eq!(tenant_b.ledger.total_exports, 1);
        assert_eq!(tenant_b.ledger.recent[0].title, "Tenant B Paper");

        let legacy_path = dir.path().join("licensing").join("ledger").join("1.jsonl");
        let tenant_a_path = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("tenant-a"))
            .join("ledger")
            .join("1.jsonl");
        let tenant_b_path = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("tenant-b"))
            .join("ledger")
            .join("1.jsonl");
        assert!(legacy_path.exists());
        assert!(tenant_a_path.exists());
        assert!(tenant_b_path.exists());

        store
            .evaluate_export_gate(
                "1",
                Some(" tenant-a "),
                DeliverableKind::SlidesPptx,
                "Tenant A Deck",
                Some(12),
                now + 3,
            )
            .expect("second tenant-a export");

        let cert_a = store
            .studio_certificate("1", Some("tenant-a"), now + 4)
            .expect("cert-a");
        let cert_b = store
            .studio_certificate("1", Some("tenant-b"), now + 4)
            .expect("cert-b");
        let cert_p = store
            .studio_certificate("1", None, now + 4)
            .expect("cert-p");
        assert_eq!(cert_a.total_verified_deliverables, 2);
        assert_eq!(cert_b.total_verified_deliverables, 1);
        assert_eq!(cert_p.total_verified_deliverables, 1);

        let sum_a = store
            .ledger_summary("1", Some("tenant-a"))
            .expect("summary-a");
        let sum_b = store
            .ledger_summary("1", Some("tenant-b"))
            .expect("summary-b");
        let sum_p = store.ledger_summary("1", None).expect("summary-p");
        assert!(sum_a.cache_hit);
        assert!(sum_b.cache_hit);
        assert!(sum_p.cache_hit);
        assert_eq!(sum_a.total_exports, 2);
        assert_eq!(sum_b.total_exports, 1);
        assert_eq!(sum_p.total_exports, 1);
        assert_eq!(sum_a.recent[0].title, "Tenant A Deck");
        assert_eq!(sum_b.recent[0].title, "Tenant B Paper");
        assert_eq!(sum_p.recent[0].title, "Personal Paper");

        // Fresh store reads legacy ledger/1.jsonl for personal scope while keeping tenants isolated.
        let cold = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        let cold_p = cold.ledger_summary("1", None).expect("cold personal");
        assert!(!cold_p.cache_hit);
        assert_eq!(cold_p.total_exports, 1);
        assert_eq!(cold_p.recent[0].title, "Personal Paper");
        assert!(
            cold.ledger_summary("1", Some("   "))
                .expect("cold blank personal")
                .cache_hit
        );
        let cold_c = cold
            .ledger_summary("1", Some("tenant-c"))
            .expect("cold tenant-c");
        assert_eq!(cold_c.total_exports, 0);

        // Even identical (exists, mtime, len) file stamps across two tenants stay cache-isolated.
        let line_a = fs::read_to_string(&legacy_path).expect("read legacy line");
        let line_b = line_a.replace("Personal Paper", "Tenant X Paper");
        assert_eq!(line_a.len(), line_b.len());
        let same_a_path = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("same-a"))
            .join("ledger")
            .join("1.jsonl");
        let same_b_path = dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("same-b"))
            .join("ledger")
            .join("1.jsonl");
        fs::create_dir_all(same_a_path.parent().expect("parent")).expect("mkdir same-a");
        fs::create_dir_all(same_b_path.parent().expect("parent")).expect("mkdir same-b");
        fs::write(&same_a_path, &line_a).expect("write same-a");
        fs::write(&same_b_path, &line_b).expect("write same-b");
        let fixed_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now);
        fs::File::options()
            .write(true)
            .open(&same_a_path)
            .expect("open same-a")
            .set_modified(fixed_mtime)
            .expect("set_modified same-a");
        fs::File::options()
            .write(true)
            .open(&same_b_path)
            .expect("open same-b")
            .set_modified(fixed_mtime)
            .expect("set_modified same-b");
        assert_eq!(FileStamp::read(&same_a_path), FileStamp::read(&same_b_path));

        let same_a = cold
            .ledger_summary("1", Some("same-a"))
            .expect("cold same-a");
        let same_b = cold
            .ledger_summary("1", Some("same-b"))
            .expect("cold same-b");
        assert!(!same_a.cache_hit);
        assert!(!same_b.cache_hit);
        assert_eq!(same_a.recent[0].title, "Personal Paper");
        assert_eq!(same_b.recent[0].title, "Tenant X Paper");
    }

    #[cfg(unix)]
    #[test]
    fn ledger_summary_rejects_symlinks_even_after_missing_cache() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let outside = dir.path().join("outside.jsonl");
        fs::write(&outside, "").expect("write outside");

        let store = LicenseStore::new(dir.path(), vec![]);
        // Populate missing-file cache first to prove Missing -> Symlink cannot hit cache.
        let empty = store.ledger_summary("1", None).expect("initial empty");
        assert_eq!(empty.total_exports, 0);

        let path = store.ledger_file("1", None).expect("ledger path");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        symlink(&outside, &path).expect("symlink ledger");
        let err = store
            .ledger_summary("1", None)
            .expect_err("symlinked ledger must be rejected");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("symlink")
            ),
            "expected symlink error, got {err:?}"
        );

        // Cold store with dangling symlink must also reject (not return empty).
        fs::remove_file(&path).expect("rm");
        symlink(dir.path().join("missing.jsonl"), &path).expect("dangling symlink");
        let cold = LicenseStore::new(dir.path(), vec![]);
        let err = cold
            .ledger_summary("1", None)
            .expect_err("dangling symlinked ledger must be rejected");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("symlink")
            ),
            "expected symlink error for dangling link, got {err:?}"
        );
    }

    #[test]
    fn ledger_summary_rejects_oversized_sparse_file_and_giant_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        let path = store.ledger_file("1", None).expect("ledger path");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");

        // 1. Oversized sparse file
        let f = fs::File::create(&path).expect("create sparse");
        f.set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
            .expect("set_len");
        let err = store
            .ledger_summary("1", None)
            .expect_err("oversized sparse ledger must be rejected");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("exceeds maximum size")
            ),
            "expected TooLarge error for sparse file, got {err:?}"
        );

        // 2. Single giant line without newline exceeding limit
        let path2 = store.ledger_file("2", None).expect("ledger path 2");
        let giant = vec![b'x'; crate::MAX_NATIVE_JSON_BODY_BYTES + 1];
        fs::write(&path2, giant).expect("write giant line");
        let err = store
            .ledger_summary("2", None)
            .expect_err("giant line ledger must be rejected");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("exceeds maximum size")
            ),
            "expected TooLarge error for giant line, got {err:?}"
        );

        // 3. Exact limit boundary with non-matching whitespace/padding still succeeds
        let path3 = store.ledger_file("3", None).expect("ledger path 3");
        let exact = vec![b' '; crate::MAX_NATIVE_JSON_BODY_BYTES];
        fs::write(&path3, exact).expect("write exact");
        let ok = store
            .ledger_summary("3", None)
            .expect("exact-limit ledger succeeds");
        assert_eq!(ok.total_exports, 0);
    }

    #[test]
    fn ledger_append_uses_csprng_receipt_id_and_refuses_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);

        let first = store
            .evaluate_export_gate(
                "1",
                None,
                DeliverableKind::PaperPdf,
                "A",
                None,
                1_720_000_000,
            )
            .expect("first export");
        let second = store
            .evaluate_export_gate(
                "1",
                None,
                DeliverableKind::PaperPdf,
                "A",
                None,
                1_720_000_000,
            )
            .expect("second export");
        assert_ne!(first.receipt.receipt_id, second.receipt.receipt_id);
        let parts: Vec<&str> = first.receipt.receipt_id.split('_').collect();
        assert_eq!(parts.len(), 4, "receipt_id={}", first.receipt.receipt_id);
        assert_eq!(parts[0], "rcpt");
        assert_eq!(parts[3].len(), 16);
        assert!(parts[3].bytes().all(|b| b.is_ascii_hexdigit()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside = dir.path().join("outside-target.jsonl");
            fs::write(&outside, "keep\n").expect("write outside");
            let ledger_path = store.ledger_file("2", None).expect("ledger path");
            fs::create_dir_all(ledger_path.parent().expect("parent")).expect("mkdir");
            symlink(&outside, &ledger_path).expect("symlink ledger");
            let err = store
                .evaluate_export_gate(
                    "2",
                    None,
                    DeliverableKind::PaperPdf,
                    "Symlink Test",
                    None,
                    1_720_000_000,
                )
                .expect_err("symlinked ledger must fail closed on append");
            assert!(
                matches!(err, StoreError::Io(ref io) if io.to_string().contains("symlink")),
                "unexpected error: {err:?}"
            );
            assert_eq!(
                fs::read_to_string(&outside).expect("read outside"),
                "keep\n"
            );
        }
    }
}
