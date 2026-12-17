//! Entitlements on the merchant's authenticated service. Only the operator can
//! publish the catalog and bind a verified purchase to a service account.
use super::crypto::{normalize_tenant, verify_and_evaluate_for_tenant};
use super::store::map_bounded_read_error;
use super::{CommercialTier, LicenseStatus, LicenseStore, LicenseSubject, StoreError};
use crate::routes::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, io};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    revision: String,
    workflows: Vec<Workflow>,
    grants: Vec<Grant>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Workflow {
    title: String,
    prompt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    license_id: String,
    owner_user_id: i64,
    tenant_id: Option<String>,
    account_user_id: String,
}

pub(crate) enum WorkflowAccess {
    Disabled,
    Denied,
    Granted(Value),
}

impl LicenseStore {
    pub(crate) fn subscriber_workflows(
        &self,
        owner: i64,
        account: &str,
        tenant: Option<&str>,
        now: u64,
    ) -> Result<WorkflowAccess, StoreError> {
        if !self.is_commercial_enforced() {
            return Ok(WorkflowAccess::Disabled);
        }
        let raw = match read_regular_nofollow_bounded(
            &self.root_dir().join("member-workflows.json"),
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) {
            Ok(raw) => raw,
            Err(BoundedReadError::NotFound) => return Ok(WorkflowAccess::Disabled),
            Err(err) => return Err(map_bounded_read_error(err, "member workflows catalog")),
        };
        let catalog: Catalog = serde_json::from_slice(&raw)?;
        let mut seen = HashSet::new();
        if catalog
            .grants
            .iter()
            .any(|grant| !seen.insert(&grant.license_id))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate subscription binding",
            )
            .into());
        }
        let normalized_tenant = normalize_tenant(tenant);
        let mut eligible: HashSet<_> = catalog
            .grants
            .iter()
            .filter(|grant| {
                grant.owner_user_id == owner
                    && grant.account_user_id == account
                    && normalize_tenant(grant.tenant_id.as_deref()) == normalized_tenant
            })
            .map(|grant| grant.license_id.as_str())
            .collect();
        if eligible.is_empty() {
            return Ok(WorkflowAccess::Denied);
        }
        // Do not consult the workstation activation, its clock, or its cached
        // report. A missing revocation list is an outage here, never an empty list.
        let records = self.read_issued_records()?;
        let revoked = self.read_revocations()?;
        let keys = self.trusted_public_keys_snapshot();
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        // The issuer appends each renewal after its predecessor. An explicit
        // binding takes precedence. Never inherit across tenants or a refund.
        for item in &records {
            if item.refunded_at.is_some() || item.revoked || revoked.contains(&item.license_id) {
                eligible.remove(item.license_id.as_str());
                continue;
            }
            if !seen.contains(&item.license_id)
                && item
                    .renewed_from
                    .as_deref()
                    .is_some_and(|id| eligible.contains(id))
                && normalize_tenant(item.tenant_id.as_deref()) == normalized_tenant
            {
                eligible.insert(item.license_id.as_str());
            }
        }
        for item in &records {
            if !eligible.contains(item.license_id.as_str())
                || item.revoked
                || item
                    .payment
                    .as_ref()
                    .is_none_or(|payment| payment.amount_minor == 0)
                || item.payment_source.is_none()
                || item
                    .order_ref
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
            {
                continue;
            }
            let mut expected_subject = LicenseSubject::personal(owner.to_string());
            expected_subject.tenant_id = normalized_tenant.map(str::to_owned);
            let report = verify_and_evaluate_for_tenant(
                Some(&item.token),
                &refs,
                &revoked,
                now,
                normalized_tenant,
                expected_subject,
            );
            if report.status == LicenseStatus::Active
                && matches!(
                    report.tier,
                    CommercialTier::Pro | CommercialTier::Lab | CommercialTier::Enterprise
                )
                && report.expires_at.is_some_and(|end| now < end)
                && report.license_id.as_deref() == Some(item.license_id.as_str())
                && report.key_id.as_deref() == Some(item.key_id.as_str())
                && normalize_tenant(report.subject.tenant_id.as_deref()) == normalized_tenant
            {
                return Ok(WorkflowAccess::Granted(
                    json!({"revision":catalog.revision,"workflows":catalog.workflows}),
                ));
            }
        }
        Ok(WorkflowAccess::Denied)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::licensing::{LicensePayload, SigningKeypair, LICENSE_PAYLOAD_SCHEMA};

    fn setup_workflow_fixture(
        license_id: &str,
        token_tenant: Option<&str>,
        grant_tenant: Option<&str>,
        now: u64,
    ) -> (tempfile::TempDir, LicenseStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let kp = SigningKeypair::generate().expect("keygen");
        let token = kp
            .sign_license(&LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
                license_id: license_id.to_owned(),
                issuer: "tofu.studio".to_owned(),
                subject: LicenseSubject {
                    owner_user_id: "31".to_owned(),
                    tenant_id: token_tenant.map(str::to_owned),
                    display_name: None,
                    billing_email: None,
                },
                tier: CommercialTier::Pro,
                seats: 1,
                max_devices: Some(5),
                issued_at: now - 10,
                expires_at: Some(now + 3600),
                grace_until: None,
                extra_features: vec![],
                denied_features: vec![],
                order_ref: Some("ord_wf".to_owned()),
            })
            .expect("sign");
        let root = dir.path().join("licensing");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("revoked.json"), "[]").expect("revoked");
        fs::write(
            root.join("issued.json"),
            serde_json::to_vec(&json!({
                "schema": "tofu.license-issued-registry/v1",
                "items": [{
                    "license_id": license_id,
                    "key_id": kp.key_id(),
                    "tier": "pro",
                    "owner_user_id": "31",
                    "seats": 1,
                    "max_devices": 5,
                    "issued_at": now - 10,
                    "expires_at": now + 3600,
                    "order_ref": "ord_wf",
                    "payment": {"currency": "CNY", "amount_minor": 19900},
                    "payment_source": "manual",
                    "token": token,
                    "revoked": false
                }]
            }))
            .expect("serialize issued"),
        )
        .expect("write issued");
        fs::write(
            root.join("member-workflows.json"),
            serde_json::to_vec(&json!({
                "revision": "r1",
                "workflows": [{"title": "Review", "prompt": "Check"}],
                "grants": [{
                    "license_id": license_id,
                    "owner_user_id": 31,
                    "tenant_id": grant_tenant,
                    "account_user_id": "acct_31"
                }]
            }))
            .expect("serialize catalog"),
        )
        .expect("write catalog");
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        (dir, store)
    }

    #[test]
    fn subscriber_workflows_requires_token_tenant_to_match_caller_tenant() {
        let now = 1_710_000_000;

        // Cross-tenant token rejected even when the catalog grant matches caller tenant.
        let (_d1, s1) = setup_workflow_fixture("lic_1", Some("other"), Some("acme"), now);
        assert!(matches!(
            s1.subscriber_workflows(31, "acct_31", Some("acme"), now)
                .expect("eval"),
            WorkflowAccess::Denied
        ));

        // Personal token rejected for tenant-scoped caller.
        let (_d2, s2) = setup_workflow_fixture("lic_2", None, Some("acme"), now);
        assert!(matches!(
            s2.subscriber_workflows(31, "acct_31", Some("acme"), now)
                .expect("eval"),
            WorkflowAccess::Denied
        ));

        // Tenant-bound token rejected for personal callers (None and blank).
        let (_d3, s3) = setup_workflow_fixture("lic_3", Some("acme"), None, now);
        for personal in [None, Some(""), Some("  ")] {
            assert!(matches!(
                s3.subscriber_workflows(31, "acct_31", personal, now)
                    .expect("eval"),
                WorkflowAccess::Denied
            ));
        }

        // Matching tenant token granted.
        let (_d4, s4) = setup_workflow_fixture("lic_4", Some("acme"), Some("acme"), now);
        assert!(matches!(
            s4.subscriber_workflows(31, "acct_31", Some("acme"), now)
                .expect("eval"),
            WorkflowAccess::Granted(_)
        ));

        // Matching personal token granted for None and empty-string callers.
        let (_d5, s5) = setup_workflow_fixture("lic_5", None, None, now);
        for personal in [None, Some("")] {
            assert!(matches!(
                s5.subscriber_workflows(31, "acct_31", personal, now)
                    .expect("eval"),
                WorkflowAccess::Granted(_)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn subscriber_workflows_rejects_live_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;

        let now = 1_710_000_000;
        let (dir, store) = setup_workflow_fixture("lic_sym", None, None, now);
        let catalog = store.root_dir().join("member-workflows.json");
        let outside = dir.path().join("outside-workflows.json");
        fs::rename(&catalog, &outside).expect("move catalog outside");
        symlink(&outside, &catalog).expect("symlink catalog");

        let Err(err) = store.subscriber_workflows(31, "acct_31", None, now) else {
            panic!("symlinked member-workflows.json must be rejected");
        };
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("symlink")
            ),
            "expected symlink error, got {err:?}"
        );

        fs::remove_file(&catalog).expect("rm");
        symlink(dir.path().join("missing.json"), &catalog).expect("dangling symlink");
        let Err(err) = store.subscriber_workflows(31, "acct_31", None, now) else {
            panic!("dangling symlinked member-workflows.json must not be Disabled");
        };
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("symlink")
            ),
            "expected symlink error for dangling link, got {err:?}"
        );
    }

    #[test]
    fn subscriber_workflows_rejects_oversized_sparse_catalog() {
        let now = 1_710_000_000;
        let (_dir, store) = setup_workflow_fixture("lic_big", None, None, now);
        let catalog = store.root_dir().join("member-workflows.json");
        let f = fs::File::create(&catalog).expect("create");
        f.set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
            .expect("set_len");

        let Err(err) = store.subscriber_workflows(31, "acct_31", None, now) else {
            panic!("oversized member-workflows.json must be rejected");
        };
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("exceeds maximum size")
            ),
            "expected TooLarge error, got {err:?}"
        );
    }
}
