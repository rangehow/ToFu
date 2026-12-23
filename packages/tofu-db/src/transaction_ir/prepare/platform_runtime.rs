//! Execution arms for model routing, providers, desktop pairing, plugins, logging, and runtime steps.

use super::super::helpers::invalid_input;
use super::super::types::TransactionIrStep;
use super::PrepareContext;
use serde_json::{json, Value};
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::SystemSchemaVersion { slot } => {
            ctx.slots[*slot] = Some(Some(
                serde_json::to_vec(&serde_json::json!({
                    "version": crate::generated_storage_operations::STORAGE_SCHEMA_VERSION,
                    "projectConsultationDispatch": 1,
                    "projectFileGrantDispatch": 1,
                    "projectFileGrantDependencies": 1,
                    "projectConsultationTextDependencies": 1,
                    (tofu_contracts::project_dispatch::LINKED_REWORK_CAPABILITY): 1,
                    (tofu_contracts::project_dispatch::SEGMENTED_GRANTS_CAPABILITY): 1,
                    (tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY): 1,
                    (tofu_contracts::coordinator_board::CAPABILITY): 1,
                    (tofu_contracts::coordinator_deadline::CAPABILITY): 1,
                    (tofu_contracts::coordinator_deadline::RECOVERY_CAPABILITY): 1,
                    (tofu_contracts::coordinator_deadline::DUE_WITNESS_CAPABILITY): 1,
                    (tofu_contracts::router_report_notice::CAPABILITY): 1,
                    (tofu_contracts::coordinator_report::FILES_CAPABILITY): 1,
                    (tofu_contracts::project_dispatch_cutover::CAPABILITY): 1,
                    (tofu_contracts::project_dispatch::SCOPE_WRITES_CAPABILITY): 1
                }))
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "schema version response cannot be encoded",
                    )
                })?,
            ));
        }
        TransactionIrStep::RateLimitRecordAndCheck { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::rate_limit::record_and_check(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::ModelRoutingGet { tenant_label, slot } => {
            ctx.slots[*slot] = Some(crate::model_routing::get(
                ctx.database,
                ctx.transaction,
                tenant_label,
            )?);
        }
        TransactionIrStep::ModelRoutingCommit {
            tenant_label,
            expected_revision,
            document_json,
            migration_receipt_json,
            updated_at,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::model_routing::commit(
                ctx.database,
                ctx.transaction,
                crate::model_routing::CommitRequest {
                    tenant_label: tenant_label.clone(),
                    expected_revision: *expected_revision,
                    document: serde_json::from_slice(document_json).map_err(|_| {
                        invalid_input("model-routing authority document is not JSON")
                    })?,
                    migration_receipt: migration_receipt_json
                        .as_ref()
                        .map(|value| serde_json::from_slice(value))
                        .transpose()
                        .map_err(|_| {
                            invalid_input("model-routing migration receipt is not JSON")
                        })?,
                    updated_at: *updated_at,
                },
            )?));
        }
        TransactionIrStep::ModelRoutingMigrationReceiptGet { tenant_label, slot } => {
            ctx.slots[*slot] = Some(crate::model_routing::migration_receipt(
                ctx.database,
                ctx.transaction,
                tenant_label,
            )?);
        }
        TransactionIrStep::ModelRoutingMigrationReceiptPut {
            tenant_label,
            receipt_json,
            initial_document_json,
            updated_at,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::model_routing::put_migration_receipt(
                ctx.database,
                ctx.transaction,
                tenant_label,
                serde_json::from_slice(receipt_json)
                    .map_err(|_| invalid_input("model-routing receipt is not JSON"))?,
                initial_document_json
                    .as_ref()
                    .map(|value| serde_json::from_slice(value))
                    .transpose()
                    .map_err(|_| invalid_input("initial model-routing document is not JSON"))?,
                *updated_at,
            )?));
        }
        TransactionIrStep::ModelRoutingSecretPut {
            tenant_label,
            secret_reference,
            ciphertext,
            key_hint,
            updated_at,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::model_routing::secret_put(
                ctx.database,
                ctx.transaction,
                tenant_label,
                secret_reference,
                ciphertext,
                key_hint,
                *updated_at,
            )?));
        }
        TransactionIrStep::ModelRoutingSecretGet {
            tenant_label,
            secret_reference,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::model_routing::secret_get(
                ctx.database,
                ctx.transaction,
                tenant_label,
                secret_reference,
            )?);
        }
        TransactionIrStep::ModelRoutingSecretList { tenant_label, slot } => {
            ctx.slots[*slot] = Some(Some(crate::model_routing::secret_list(
                ctx.database,
                ctx.transaction,
                tenant_label,
            )?));
        }
        TransactionIrStep::ModelRoutingSecretDelete {
            tenant_label,
            secret_reference,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::model_routing::secret_delete(
                ctx.database,
                ctx.transaction,
                tenant_label,
                secret_reference,
            )?));
        }
        TransactionIrStep::ModelRoutingSecretPrune {
            tenant_label,
            active_secret_references,
            updated_before,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::model_routing::secret_prune(
                ctx.database,
                ctx.transaction,
                tenant_label,
                active_secret_references,
                *updated_before,
            )?));
        }
        TransactionIrStep::ProviderCreate {
            tenant_label,
            provider_id,
            document_json,
            physical_updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::provider::create(
                ctx.database,
                ctx.transaction,
                tenant_label,
                provider_id,
                document_json,
                *physical_updated_at_ms,
            )?));
        }
        TransactionIrStep::ProviderGet {
            tenant_label,
            provider_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::provider::get(
                ctx.database,
                ctx.transaction,
                tenant_label,
                provider_id,
            )?);
        }
        TransactionIrStep::ProviderList { tenant_label, slot } => {
            ctx.slots[*slot] = Some(Some(crate::provider::list(
                ctx.database,
                ctx.transaction,
                tenant_label,
            )?));
        }
        TransactionIrStep::ProviderUpdate {
            tenant_label,
            provider_id,
            updates_json,
            updated_at,
            physical_updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::provider::update(
                ctx.database,
                ctx.transaction,
                tenant_label,
                provider_id,
                updates_json,
                *updated_at,
                *physical_updated_at_ms,
            )?);
        }
        TransactionIrStep::ProviderDelete {
            tenant_label,
            provider_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::provider::delete(
                ctx.database,
                ctx.transaction,
                tenant_label,
                provider_id,
            )?));
        }
        TransactionIrStep::ProviderTouch {
            tenant_label,
            provider_id,
            used_at,
            physical_updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::provider::touch(
                ctx.database,
                ctx.transaction,
                tenant_label,
                provider_id,
                *used_at,
                *physical_updated_at_ms,
            )?));
        }
        TransactionIrStep::DesktopPairingReplacement {
            request,
            now_unix_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::desktop_pairing::replace(
                ctx.database,
                ctx.transaction,
                request,
                *now_unix_ms,
            )?));
        }
        TransactionIrStep::DesktopConnectionObservation {
            observation,
            now_unix_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::desktop_wait_registration::observe(
                ctx.database,
                ctx.transaction,
                observation,
                *now_unix_ms,
            )?));
        }
        TransactionIrStep::DesktopWaitDelivery {
            request,
            now_unix_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::desktop_wait_registration::deliver(
                ctx.database,
                ctx.transaction,
                request,
                *now_unix_ms,
            )?));
        }
        TransactionIrStep::DesktopWaitRegistration {
            request,
            now_unix_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::desktop_wait_registration::register(
                ctx.database,
                ctx.transaction,
                request,
                *now_unix_ms,
            )?));
        }
        TransactionIrStep::DesktopTokenDetach {
            request,
            now_unix_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::desktop_pairing::detach(
                ctx.database,
                ctx.transaction,
                request,
                *now_unix_ms,
            )?));
        }
        TransactionIrStep::DesktopPairingRedemption {
            request,
            now_unix_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::desktop_pairing::redeem(
                ctx.database,
                ctx.transaction,
                request,
                *now_unix_ms,
            )?));
        }
        TransactionIrStep::DeviceNodeWitness {
            key,
            logical_key,
            owner,
            node_id,
            version,
            credential,
            state,
            slot,
        } => {
            let row = crate::versioned_document::get(
                ctx.database,
                ctx.transaction,
                key,
                if node_id.is_some() {
                    "desktop.node.v1"
                } else {
                    "desktop.device_policy.v1"
                },
                logical_key,
            )?;
            let matches = if let Some(bytes) = row {
                let row: Value = serde_json::from_slice(&bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                row["version"].as_u64() == Some(*version)
                    && row["value"]["owner"].as_u64() == Some(*owner)
                    && node_id.as_ref().is_none_or(|node_id| {
                        row["value"]["credentialId"].as_str() == credential.as_deref()
                            && row["value"]["nodeId"].as_str() == Some(node_id.as_str())
                            && state
                                .is_none_or(|state| row["value"]["state"].as_str() == Some(state))
                    })
            } else {
                *version == 0 && credential.is_none() && state.is_none()
            };
            if !matches {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Device incarnation or policy changed",
                ));
            }
            ctx.slots[*slot] = Some(Some(
                serde_json::to_vec(&json!({"version": version}))
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            ));
        }
        TransactionIrStep::LogAggregateFlush {
            rows_json,
            cutoff_ms,
            updated_at_ms,
            slot,
        } => {
            let rows: Vec<crate::log_aggregate::FlushRow> = serde_json::from_slice(rows_json)
                .map_err(|_| invalid_input("log-aggregate flush rows are malformed"))?;
            ctx.slots[*slot] = Some(Some(crate::log_aggregate::flush(
                ctx.database,
                ctx.transaction,
                &rows,
                *cutoff_ms,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::LogAggregateQuery {
            level,
            q,
            sort,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::log_aggregate::query(
                ctx.database,
                ctx.transaction,
                level,
                q,
                *sort,
                *limit,
            )?));
        }
        TransactionIrStep::PluginRegister {
            manifest_json,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::plugin::register(
                ctx.database,
                ctx.transaction,
                manifest_json,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::PluginManifestGet { namespace, slot } => {
            ctx.slots[*slot] = Some(Some(crate::plugin::manifest_get(
                ctx.database,
                ctx.transaction,
                namespace,
            )?));
        }
        TransactionIrStep::PluginRowOperation { request, slot } => {
            ctx.slots[*slot] = Some(crate::plugin_rows::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::BrowserSiteObservationGet {
            origin,
            route_family,
            operation,
            now_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::browser_site_observation::get(
                ctx.database,
                ctx.transaction,
                &crate::browser_site_observation::Identity {
                    origin: origin.clone(),
                    route_family: route_family.clone(),
                    operation: operation.clone(),
                },
                *now_ms,
            )?);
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
            ctx.slots[*slot] = Some(crate::browser_site_observation::record(
                ctx.database,
                ctx.transaction,
                &crate::browser_site_observation::RecordRequest {
                    identity: crate::browser_site_observation::Identity {
                        origin: origin.clone(),
                        route_family: route_family.clone(),
                        operation: operation.clone(),
                    },
                    outcome: outcome.clone(),
                    observed_at_ms: *observed_at_ms,
                    observation_json: observation_json.clone(),
                },
                *committed_at_ms,
            )?);
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (platform_runtime)"
            )));
        }
    }
    Ok(())
}
