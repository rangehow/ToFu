//! Validation rules for model routing, providers, desktop pairing, plugins, logging, and runtime steps.

use std::io;
use serde_json::Value;
use crate::generated_tofudb_ir::{MAX_MODEL_ROUTING_CIPHERTEXT_CHARACTERS, MAX_MODEL_ROUTING_KEY_HINT_CHARACTERS, MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS, MAX_MODEL_ROUTING_TIMESTAMP_SECONDS};
use super::super::helpers::{invalid_input, valid_model_routing_json_object, validate_model_routing_slot, validate_provider_step_slot};
use super::super::types::TransactionIrStep;
use super::ValidationState;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::DesktopPairingReplacement { request, now_unix_ms, .. }
            if !request.valid() || *now_unix_ms == 0 =>
        {
            return Err(invalid_input("invalid desktop pairing replacement step"));
        }
        TransactionIrStep::DesktopConnectionObservation { observation, now_unix_ms, .. } if !observation.valid(*now_unix_ms) => {
            return Err(invalid_input("invalid desktop connection observation"));
        }
        TransactionIrStep::DesktopWaitDelivery { request, now_unix_ms, .. } if !request.valid(*now_unix_ms) => {
            return Err(invalid_input("invalid desktop wait delivery observation"));
        }
        TransactionIrStep::DesktopWaitRegistration { now_unix_ms, .. } if *now_unix_ms == 0 => {
            return Err(invalid_input("invalid desktop wait registration time"));
        }
        TransactionIrStep::DesktopTokenDetach { request, now_unix_ms, .. }
            if !request.valid() || *now_unix_ms == 0 =>
        {
            return Err(invalid_input("invalid desktop token detach step"));
        }
        TransactionIrStep::DesktopPairingRedemption { request, now_unix_ms, .. }
            if !request.valid() || *now_unix_ms == 0 =>
        {
            return Err(invalid_input("invalid desktop pairing redemption step"));
        }
        _ => {}
    }
    match step {
        TransactionIrStep::SystemSchemaVersion { slot }
        | TransactionIrStep::RateLimitRecordAndCheck { slot, .. }
        | TransactionIrStep::DesktopPairingReplacement { slot, .. }
        | TransactionIrStep::DesktopConnectionObservation { slot, .. }
        | TransactionIrStep::DesktopWaitDelivery { slot, .. }
        | TransactionIrStep::DesktopWaitRegistration { slot, .. }
        | TransactionIrStep::DesktopTokenDetach { slot, .. }
        | TransactionIrStep::DesktopPairingRedemption { slot, .. }
        | TransactionIrStep::DeviceNodeWitness { slot, .. }
        => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::LogAggregateFlush {
            rows_json,
            updated_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if *updated_at_ms == 0
                || !serde_json::from_slice::<Vec<crate::log_aggregate::FlushRow>>(rows_json)
                    .is_ok_and(|rows| {
                        rows.len()
                            <= crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_FLUSH_BATCH
                            && rows.iter().all(|row| row.valid())
                    })
            {
                return Err(invalid_input("invalid log-aggregate flush step"));
            }
            ctx.literal_bytes =
                ctx.literal_bytes.checked_add(rows_json.len()).ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::LogAggregateQuery {
            level,
            q,
            limit,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if level.chars().count()
                > crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_LEVEL_CHARACTERS
                || q.chars().count()
                    > crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS
                || !(1..=crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_QUERY_ROWS)
                    .contains(limit)
            {
                return Err(invalid_input("invalid log-aggregate query step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(level.len())
                .and_then(|bytes| bytes.checked_add(q.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::PluginRegister {
            manifest_json,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if serde_json::from_slice::<Value>(manifest_json).is_err() {
                return Err(invalid_input("invalid plugin manifest step"));
            }
            ctx.literal_bytes =
                ctx.literal_bytes
                    .checked_add(manifest_json.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
        }
        TransactionIrStep::PluginManifestGet { namespace, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if namespace.chars().count()
                > crate::generated_tofudb_ir::MAX_PLUGIN_NAMESPACE_CHARACTERS
            {
                return Err(invalid_input("invalid plugin manifest step"));
            }
            ctx.literal_bytes =
                ctx.literal_bytes.checked_add(namespace.len()).ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::PluginRowOperation { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes =
                ctx.literal_bytes
                    .checked_add(request.validate()?)
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
        }
        TransactionIrStep::BrowserSiteObservationRecord {
            origin,
            route_family,
            operation,
            outcome,
            observed_at_ms,
            observation_json,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if !crate::browser_site_observation::valid_identity(
                origin,
                route_family,
                operation,
            ) || !matches!(
                outcome.as_str(),
                "success"
                    | "not_observed"
                    | "structure_mismatch"
                    | "not_found"
                    | "auth_challenge"
                    | "rate_limited"
                    | "transient_failure"
                    | "policy_denied"
            ) || *observed_at_ms == 0
                || *committed_at_ms == 0
                || (outcome == "success") != observation_json.is_some()
                || observation_json.as_ref().is_some_and(|bytes| {
                    bytes.len()
                        > crate::generated_tofudb_ir::MAX_BROWSER_SITE_OBSERVATION_BYTES
                })
            {
                return Err(invalid_input(
                    "invalid browser site observation record step",
                ));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(origin.len())
                .and_then(|bytes| bytes.checked_add(route_family.len()))
                .and_then(|bytes| bytes.checked_add(operation.len()))
                .and_then(|bytes| bytes.checked_add(outcome.len()))
                .and_then(|bytes| {
                    bytes.checked_add(observation_json.as_ref().map_or(0, Vec::len))
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::BrowserSiteObservationGet {
            origin,
            route_family,
            operation,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if !crate::browser_site_observation::valid_identity(
                origin,
                route_family,
                operation,
            ) {
                return Err(invalid_input("invalid browser site observation get step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(origin.len())
                .and_then(|bytes| bytes.checked_add(route_family.len()))
                .and_then(|bytes| bytes.checked_add(operation.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ModelRoutingGet { tenant_label, slot }
        | TransactionIrStep::ModelRoutingMigrationReceiptGet { tenant_label, slot }
        | TransactionIrStep::ModelRoutingSecretList { tenant_label, slot } => {
            validate_model_routing_slot(&mut ctx.initialized_slots, *slot, tenant_label)?;
            ctx.literal_bytes =
                ctx.literal_bytes
                    .checked_add(tenant_label.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
        }
        TransactionIrStep::ModelRoutingCommit {
            tenant_label,
            document_json,
            migration_receipt_json,
            updated_at,
            slot,
            ..
        } => {
            validate_model_routing_slot(&mut ctx.initialized_slots, *slot, tenant_label)?;
            if !valid_model_routing_json_object(document_json)
                || migration_receipt_json
                    .as_ref()
                    .is_some_and(|value| !valid_model_routing_json_object(value))
                || !updated_at.is_finite()
                || !(0.0..=MAX_MODEL_ROUTING_TIMESTAMP_SECONDS).contains(updated_at)
            {
                return Err(invalid_input("invalid model-routing commit step"));
            }
            // The owner-bound blob codec owns durable document bodies.
            // The shared literal budget still applies to IR metadata.
            ctx.literal_bytes =
                ctx.literal_bytes
                    .checked_add(tenant_label.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR metadata exceeds its bound")
                    })?;
        }
        TransactionIrStep::ModelRoutingMigrationReceiptPut {
            tenant_label,
            receipt_json,
            initial_document_json,
            updated_at,
            slot,
        } => {
            validate_model_routing_slot(&mut ctx.initialized_slots, *slot, tenant_label)?;
            if !valid_model_routing_json_object(receipt_json)
                || initial_document_json
                    .as_ref()
                    .is_some_and(|value| !valid_model_routing_json_object(value))
                || !updated_at.is_finite()
                || !(0.0..=MAX_MODEL_ROUTING_TIMESTAMP_SECONDS).contains(updated_at)
            {
                return Err(invalid_input("invalid model-routing receipt step"));
            }
            // The owner-bound blob codec owns durable document bodies.
            // The shared literal budget still applies to IR metadata.
            ctx.literal_bytes =
                ctx.literal_bytes
                    .checked_add(tenant_label.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR metadata exceeds its bound")
                    })?;
        }
        TransactionIrStep::ModelRoutingSecretGet {
            tenant_label,
            secret_reference,
            slot,
        }
        | TransactionIrStep::ModelRoutingSecretDelete {
            tenant_label,
            secret_reference,
            slot,
        } => {
            validate_model_routing_slot(&mut ctx.initialized_slots, *slot, tenant_label)?;
            if secret_reference.is_empty()
                || secret_reference.chars().count()
                    > MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS
            {
                return Err(invalid_input("invalid model-routing secret identity step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(tenant_label.len())
                .and_then(|bytes| bytes.checked_add(secret_reference.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ModelRoutingSecretPut {
            tenant_label,
            secret_reference,
            ciphertext,
            key_hint,
            updated_at,
            slot,
        } => {
            validate_model_routing_slot(&mut ctx.initialized_slots, *slot, tenant_label)?;
            if secret_reference.is_empty()
                || secret_reference.chars().count()
                    > MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS
                || ciphertext.is_empty()
                || ciphertext.chars().count() > MAX_MODEL_ROUTING_CIPHERTEXT_CHARACTERS
                || key_hint.chars().count() > MAX_MODEL_ROUTING_KEY_HINT_CHARACTERS
                || !updated_at.is_finite()
                || !(0.0..=MAX_MODEL_ROUTING_TIMESTAMP_SECONDS).contains(updated_at)
            {
                return Err(invalid_input("invalid model-routing secret put step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(tenant_label.len())
                .and_then(|bytes| bytes.checked_add(secret_reference.len()))
                .and_then(|bytes| bytes.checked_add(ciphertext.len()))
                .and_then(|bytes| bytes.checked_add(key_hint.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ModelRoutingSecretPrune {
            tenant_label,
            active_secret_references,
            updated_before,
            slot,
        } => {
            validate_model_routing_slot(&mut ctx.initialized_slots, *slot, tenant_label)?;
            if active_secret_references.iter().any(|reference| {
                reference.is_empty()
                    || reference.chars().count()
                        > MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS
            }) || !updated_before.is_finite()
                || !(0.0..=MAX_MODEL_ROUTING_TIMESTAMP_SECONDS).contains(updated_before)
            {
                return Err(invalid_input("invalid model-routing secret prune step"));
            }
            ctx.literal_bytes = active_secret_references
                .iter()
                .try_fold(ctx.literal_bytes + tenant_label.len(), |bytes, reference| {
                    bytes.checked_add(reference.len())
                })
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ProviderCreate {
            tenant_label,
            provider_id,
            document_json,
            physical_updated_at_ms,
            slot,
        } => {
            validate_provider_step_slot(
                &mut ctx.initialized_slots,
                *slot,
                tenant_label,
                Some(provider_id),
            )?;
            if document_json.is_empty() || *physical_updated_at_ms == 0 {
                return Err(invalid_input("invalid provider create step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(tenant_label.len())
                .and_then(|bytes| bytes.checked_add(provider_id.len()))
                .and_then(|bytes| bytes.checked_add(document_json.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ProviderGet {
            tenant_label,
            provider_id,
            slot,
        }
        | TransactionIrStep::ProviderDelete {
            tenant_label,
            provider_id,
            slot,
        } => {
            validate_provider_step_slot(
                &mut ctx.initialized_slots,
                *slot,
                tenant_label,
                Some(provider_id),
            )?;
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(tenant_label.len())
                .and_then(|bytes| bytes.checked_add(provider_id.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ProviderList { tenant_label, slot } => {
            validate_provider_step_slot(&mut ctx.initialized_slots, *slot, tenant_label, None)?;
            ctx.literal_bytes =
                ctx.literal_bytes
                    .checked_add(tenant_label.len())
                    .ok_or_else(|| {
                        invalid_input("Transaction IR literal byte count overflow")
                    })?;
        }
        TransactionIrStep::ProviderUpdate {
            tenant_label,
            provider_id,
            updates_json,
            updated_at,
            physical_updated_at_ms,
            slot,
        } => {
            validate_provider_step_slot(
                &mut ctx.initialized_slots,
                *slot,
                tenant_label,
                Some(provider_id),
            )?;
            if updates_json.is_empty()
                || !updated_at.is_finite()
                || *updated_at < 0.0
                || *physical_updated_at_ms == 0
            {
                return Err(invalid_input("invalid provider update step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(tenant_label.len())
                .and_then(|bytes| bytes.checked_add(provider_id.len()))
                .and_then(|bytes| bytes.checked_add(updates_json.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        TransactionIrStep::ProviderTouch {
            tenant_label,
            provider_id,
            used_at,
            physical_updated_at_ms,
            slot,
        } => {
            validate_provider_step_slot(
                &mut ctx.initialized_slots,
                *slot,
                tenant_label,
                Some(provider_id),
            )?;
            if !used_at.is_finite() || *used_at < 0.0 || *physical_updated_at_ms == 0 {
                return Err(invalid_input("invalid provider touch step"));
            }
            ctx.literal_bytes = ctx.literal_bytes
                .checked_add(tenant_label.len())
                .and_then(|bytes| bytes.checked_add(provider_id.len()))
                .ok_or_else(|| {
                    invalid_input("Transaction IR literal byte count overflow")
                })?;
        }
        _ => unreachable!("step {step:?} dispatched to wrong validate domain (platform_runtime)"),
    }
    let identity_bytes = match step {
        TransactionIrStep::RateLimitRecordAndCheck { request, .. } => {
            if !crate::rate_limit::valid_request(request) {
                return Err(invalid_input("invalid rate-limit admission step"));
            }
            request.endpoint.len() + request.client_key.len() + request.event_id.len()
        }
        _ => 0,
    };
    ctx.literal_bytes = ctx
        .literal_bytes
        .checked_add(identity_bytes)
        .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
    Ok(())
}
