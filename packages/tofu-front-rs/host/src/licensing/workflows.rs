//! Entitlements on the merchant's authenticated service. Only the operator can
//! publish the catalog and bind a verified purchase to a service account.
use super::{
    verify_and_evaluate, CommercialTier, LicenseStatus, LicenseStore, LicenseSubject, StoreError,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, fs, io};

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
        let raw = match fs::read(self.root_dir().join("member-workflows.json")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(WorkflowAccess::Disabled)
            }
            other => other?,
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
        let eligible: HashSet<_> = catalog
            .grants
            .iter()
            .filter(|grant| {
                grant.owner_user_id == owner
                    && grant.account_user_id == account
                    && grant.tenant_id.as_deref() == tenant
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
        for item in records {
            if !eligible.contains(item.license_id.as_str())
                || item.revoked
                || item.payment.is_none_or(|payment| payment.amount_minor == 0)
                || item.payment_source.is_none()
                || item
                    .order_ref
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
            {
                continue;
            }
            let report = verify_and_evaluate(
                Some(&item.token),
                &refs,
                &revoked,
                now,
                LicenseSubject::personal(owner.to_string()),
            );
            if report.status == LicenseStatus::Active
                && matches!(
                    report.tier,
                    CommercialTier::Pro | CommercialTier::Lab | CommercialTier::Enterprise
                )
                && report.expires_at.is_some_and(|end| now < end)
                && report.license_id.as_deref() == Some(item.license_id.as_str())
                && report.key_id.as_deref() == Some(item.key_id.as_str())
            {
                return Ok(WorkflowAccess::Granted(
                    json!({"revision":catalog.revision,"workflows":catalog.workflows}),
                ));
            }
        }
        Ok(WorkflowAccess::Denied)
    }
}
