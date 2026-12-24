//! Operator-confirmed events. No external message or money movement.
use super::{
    is_revoked_record, write_json_atomic, AdminError, AdminMintRequest, AdminOverview,
    IssuedLicenseRecord, LicenseStore, LicenseSubject, StoredIssuedRegistry,
    ISSUED_REGISTRY_SCHEMA,
};
use crate::licensing::{
    crypto::{normalize_tenant, verify_and_evaluate_for_tenant},
    LicenseStatus,
};
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Delivered,
    Refunded,
}

fn invalid(reason: &str) -> AdminError {
    AdminError::InvalidInput(reason.to_owned())
}

pub(super) fn extend(from: u64, days: u64) -> Result<u64, AdminError> {
    // UTC seconds. Reject overflow, including values outside the ECMAScript Date range.
    const JS_DATE_MAX_SECONDS: u64 = 8_640_000_000_000;
    days.checked_mul(86_400)
        .and_then(|delta| from.checked_add(delta))
        .filter(|end| *end <= JS_DATE_MAX_SECONDS)
        .ok_or_else(|| invalid("Invalid license term"))
}

fn paid(record: &IssuedLicenseRecord) -> bool {
    record.payment.as_ref().is_some_and(|p| p.amount_minor > 0)
        && record
            .order_ref
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

fn has_successor(records: &[IssuedLicenseRecord], id: &str, revoked: &HashSet<&str>) -> bool {
    records
        .iter()
        .any(|r| r.renewed_from.as_deref() == Some(id) && !is_revoked_record(r, revoked))
}

impl LicenseStore {
    // The caller holds both registry locks. Verify the predecessor at its original
    // issuance time so a lapsed subscription can still be renewed.
    pub(super) fn renewal_record<'a>(
        &self,
        records: &'a [IssuedLicenseRecord],
        id: &str,
        req: &AdminMintRequest,
        tenant: Option<&str>,
        seats: u32,
        now: u64,
    ) -> Result<&'a IssuedLicenseRecord, AdminError> {
        let old = records
            .iter()
            .find(|r| r.license_id == id)
            .ok_or_else(|| invalid("Unknown prior license"))?;
        let revoked: HashSet<String> = self
            .read_registry_list("revoked.json")?
            .into_iter()
            .collect();
        let revoked_set: HashSet<&str> = revoked.iter().map(String::as_str).collect();
        let normalized_tenant = normalize_tenant(tenant);
        if !paid(old)
            || old.refunded_at.is_some()
            || old.revoked
            || old.expires_at.is_none()
            || old.issued_at > now
            || req.payment.is_none()
            || req.days.unwrap_or(0) == 0
            || old.tier != req.tier
            || old.seats != seats
            || normalize_tenant(old.tenant_id.as_deref()) != normalized_tenant
            || has_successor(records, id, &revoked_set)
        {
            return Err(invalid(
                "Use the latest paid license, same plan and a new paid term",
            ));
        }
        let keys = self.trusted_public_keys_snapshot();
        let refs: Vec<_> = keys.iter().map(String::as_str).collect();
        let report = verify_and_evaluate_for_tenant(
            Some(&old.token),
            &refs,
            &revoked,
            old.issued_at,
            normalized_tenant,
            LicenseSubject::personal(&old.owner_user_id),
        );
        if report.status != LicenseStatus::Active
            || report.license_id.as_deref() != Some(id)
            || report.issued_at != Some(old.issued_at)
            || report.expires_at != old.expires_at
            || report.tier != old.tier
            || report.seats != old.seats
            || report.subject.owner_user_id != old.owner_user_id
            || report.max_devices != old.max_devices
        {
            return Err(invalid(
                "Previous license is revoked or its signature does not match the ledger",
            ));
        }
        Ok(old)
    }

    pub(crate) fn confirm_fulfillment(
        &self,
        id: &str,
        action: Action,
        now: u64,
    ) -> Result<AdminOverview, AdminError> {
        {
            let _lock = self.admin_mutation_lock();
            let _file_lock = self.lock_registry()?;
            let mut records = self.read_issued_records()?;
            let idx = records
                .iter()
                .position(|r| r.license_id == id)
                .ok_or_else(|| invalid("Unknown license"))?;
            if !paid(&records[idx]) {
                return Err(invalid("Only paid orders can be fulfilled or refunded"));
            }
            let mut revoked = self.read_registry_list("revoked.json")?;
            let successor = {
                let revoked_set: HashSet<&str> = revoked.iter().map(String::as_str).collect();
                has_successor(&records, id, &revoked_set)
            };
            let item = &mut records[idx];
            match action {
                Action::Delivered if item.delivered_at.is_some() => {}
                Action::Delivered => {
                    if item.refunded_at.is_some()
                        || item.revoked
                        || revoked.contains(&item.license_id)
                        || successor
                        || item.issued_at > now
                        || item.expires_at.is_some_and(|end| now >= end)
                    {
                        return Err(invalid("This license cannot be delivered"));
                    }
                    item.delivered_at = Some(now);
                }
                Action::Refunded => {
                    if successor {
                        return Err(invalid(
                            "Resolve the newer renewal before refunding this order",
                        ));
                    }
                    // Fail closed after a partial write. Retrying completes the receipt.
                    if !revoked.contains(&item.license_id) {
                        revoked.push(item.license_id.clone());
                        revoked.sort();
                        write_json_atomic(&self.root_dir().join("revoked.json"), &revoked)?;
                    }
                    item.refunded_at.get_or_insert(now);
                }
            }
            let registry = StoredIssuedRegistry {
                schema: ISSUED_REGISTRY_SCHEMA.to_owned(),
                items: records,
            };
            write_json_atomic(&self.issued_registry_file(), &registry)?;
        }
        Ok(self.admin_overview(now)?)
    }
}
