//! Pure-Rust commercial deliverable export gate, append-only provenance ledger,
//! O(1) exact-invalidation summary cache, and machine-verifiable Studio
//! Provenance Certificate generator.
//!
//! Uses `ring::digest::SHA256` directly (zero additional dependencies).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};

use crate::licensing::model::{AccessDecision, CommercialFeature, CommercialTier, LicenseStatus};
use crate::licensing::store::{validate_owner_id, FileStamp, LicenseStore, StoreError};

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

fn sha256_hex(input: &str) -> String {
    let d = digest(&SHA256, input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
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
    fn ledger_file(&self, owner_user_id: &str) -> Result<PathBuf, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        Ok(self
            .root_dir()
            .join("ledger")
            .join(format!("{owner}.jsonl")))
    }

    /// Read the owner's deliverable ledger summary in O(1) from memory while the
    /// owner's append-only ledger file stamp is unchanged.
    pub fn ledger_summary(
        &self,
        owner_user_id: &str,
    ) -> Result<DeliverableLedgerSummary, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let path = self.ledger_file(owner)?;
        let stamp = FileStamp::read(&path);

        if let Some(cached) = self.read_cached_ledger(owner, stamp) {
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

        if stamp.exists {
            let file = fs::File::open(&path)?;
            let reader = BufReader::new(file);
            for line in reader.lines() {
                let Ok(text) = line else { continue };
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

        self.write_cached_ledger(owner, stamp, summary.clone());
        Ok(summary)
    }

    /// Evaluate the owner's commercial entitlement for a deliverable export and
    /// atomically append a tamper-evident SHA-256 provenance receipt to the
    /// owner's ledger.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_export_gate(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        feature: CommercialFeature,
        kind: DeliverableKind,
        title: &str,
        pages: Option<u32>,
        now_unix: u64,
    ) -> Result<ExportGateEvaluation, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let (snap, decision) = self.check_feature(owner, tenant_id, feature, now_unix)?;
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
        let receipt_id = format!("rcpt_{now_unix}_{seq}");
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

        let path = self.ledger_file(owner)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        {
            let _lock = self.ledger_mutation_lock();
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&path)?;
            let mut line = serde_json::to_string(&receipt)?;
            line.push('\n');
            file.write_all(line.as_bytes())?;
            file.sync_all()?;
        }

        // Exact file-stamp invalidation automatically refreshes summary
        let ledger = self.ledger_summary(owner)?;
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
        let ledger = self.ledger_summary(owner)?;

        let canonical = format!(
            "{STUDIO_CERTIFICATE_SCHEMA}|{owner}|{}|{}|{}|{}|{}|{}|{}|{}",
            snap.report.subject.tenant_id.as_deref().unwrap_or(""),
            snap.report.tier.as_str(),
            snap.report.license_id.as_deref().unwrap_or("community"),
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
                CommercialFeature::PdfRelayoutFullExport,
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
        let cached = store.ledger_summary("1").expect("cached ledger");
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
                CommercialFeature::SlidesMorphCleanExport,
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
}
