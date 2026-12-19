//! Authenticated control operations served outside the semantic catalog.
//!
//! `system.health` and `system.metrics` observe the daemon itself. They answer
//! from lock-free counters, observer handles with their own locks, and static
//! launch configuration — never from the authority mutex, so observing the
//! engine can never queue behind commits. They dispatch inside the
//! authenticated storage.v2 session but ahead of semantic admission, which
//! keeps them out of the application operation catalog and the semantic
//! differential gate: they expose engine state, not owner data. Payload
//! contracts are versioned (`tofu-db.system-health.v1` /
//! `tofu-db.system-metrics.v1`) and every field set is fixed and bounded.

use serde_json::{json, Value};

use crate::authority_gc_online::OnlineGarbageCollectionObserver;
use crate::authority_watch::AuthorityContentionObserver;
use crate::background_pack::BackgroundPackerObserver;
use crate::fsync_stats;
use crate::generated_storage_v2::{STATUS_BAD_REQUEST, STATUS_UNAVAILABLE};
use crate::listener::LoopbackListenerObserver;
use crate::maintenance::MaintenanceObserver;
use crate::online_backup::OnlineBackupObserver;
use crate::protocol::{Request, Response, PROTOCOL_VERSION};
use std::io;

pub const SYSTEM_HEALTH_OPERATION: &str = "system.health";
pub const SYSTEM_METRICS_OPERATION: &str = "system.metrics";
pub const SYSTEM_BACKUP_OPERATION: &str = "system.backup";
pub const SYSTEM_HEALTH_CONTRACT: &str = "tofu-db.system-health.v1";
pub const SYSTEM_METRICS_CONTRACT: &str = "tofu-db.system-metrics.v1";
pub const SYSTEM_BACKUP_CONTRACT: &str = "tofu-db.system-backup.v1";

/// Observation handles the daemon shares with every connection. Each field is
/// either an observer with its own lock or static launch data; no field ever
/// touches the authority mutex.
#[derive(Clone, Default)]
pub struct ControlObservers {
    pub wal_write_buffer: Option<crate::wal::WalBarrier>,
    pub listener: Option<LoopbackListenerObserver>,
    pub maintenance: Option<MaintenanceObserver>,
    pub packer: Option<BackgroundPackerObserver>,
    pub online_gc: Option<OnlineGarbageCollectionObserver>,
    pub search_gc: Option<OnlineGarbageCollectionObserver>,
    pub online_backup: Option<OnlineBackupObserver>,
    pub authority_watch: Option<AuthorityContentionObserver>,
    pub wal_durability: Option<&'static str>,
    pub wal_flush_interval_milliseconds: Option<u64>,
    pub resource_budget: Option<Value>,
    pub canonical_json_cache: Option<crate::authority::CanonicalProofCacheObserver>,
    pub published_queries: Option<crate::authority::PublishedQueryObserver>,
    pub decoded_chunk_cache: Option<crate::authority::DecodedChunkCacheObserver>,
    pub blob_codec_pool: Option<crate::blob::BlobCodecPoolObserver>,
    /// Live search projection handle: `searchProjectionAvailable` in the
    /// launch resource budget is frozen at boot, but the deferred index
    /// opens (or fails) afterwards, so health/metrics re-read availability
    /// from the projection itself whenever this is present.
    pub search_projection: Option<
        std::sync::Arc<std::sync::Mutex<crate::turn_search_projection::TurnSearchProjection>>,
    >,
}

pub fn is_control_operation(name: &str) -> bool {
    matches!(
        name,
        SYSTEM_HEALTH_OPERATION | SYSTEM_METRICS_OPERATION | SYSTEM_BACKUP_OPERATION
    )
}

/// Answer a control operation. `is_control_operation` gates dispatch, so any
/// non-health name reaching this point is the metrics operation.
pub(crate) fn respond(
    request: &Request,
    schema_id: u32,
    observers: Option<&ControlObservers>,
) -> Response {
    let fallback = ControlObservers::default();
    let observers = observers.unwrap_or(&fallback);
    if request.operation == SYSTEM_BACKUP_OPERATION {
        return backup_response(request, schema_id, observers);
    }
    let payload = if request.operation == SYSTEM_HEALTH_OPERATION {
        health_payload(observers)
    } else {
        metrics_payload(observers)
    };
    // Serialization of a fixed-shape payload cannot fail; stay total anyway
    // because a control response must never take down the connection.
    let payload = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    Response {
        correlation_id: request.correlation_id,
        schema_id,
        payload,
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    }
}

/// `system.backup` rings the online driver's doorbell and waits (on this
/// connection's thread, outside the authority mutex) for an epoch anchored
/// after this request, bounded by the same deadline. The scheduler's receipt contract
/// (`ok` + nonempty `backup`/`manifest` + nonnegative integer `bytes`) is
/// the success payload; every failure is a retryable storage error.
fn backup_response(request: &Request, schema_id: u32, observers: &ControlObservers) -> Response {
    let result = observers
        .online_backup
        .as_ref()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "online backup driver is not running",
            )
        })
        .and_then(|observer| observer.run_and_wait(request.deadline_unix_ms));
    match result {
        Ok(report) => {
            let payload = serde_json::json!({
                "contract": SYSTEM_BACKUP_CONTRACT,
                "ok": report.ok,
                "backend": report.backend,
                "artifact_kind": report.artifact_kind,
                "backup": report.backup,
                "manifest": report.manifest,
                "bytes": report.bytes,
                "sha256": report.sha256,
                "durable_sequence": report.durable_sequence,
                "copied_blocks": report.copied_blocks,
                "copied_block_bytes": report.copied_block_bytes,
                "manifest_bytes": report.manifest_bytes,
                "present_subgraphs": report.present_subgraphs,
                "source_reads": report.source_reads,
                "tail_transactions": report.tail_transactions,
                "anchor_hold_ms": report.anchor_hold_ms,
                "copy_ms": report.copy_ms,
                "prune_ms": report.prune_ms,
                "elapsed_ms": report.elapsed_ms,
                "retained_generations": report.retained_generations,
                "prune_error": report.prune_error,
                "pruned_generations": report.pruned_generations,
                "pruned_block_bytes": report.pruned_block_bytes,
            });
            Response {
                correlation_id: request.correlation_id,
                schema_id,
                payload: serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec()),
                status: 0,
                error_code: None,
                error_message: None,
                retryable: false,
            }
        }
        Err(error) => {
            let status = match error.kind() {
                io::ErrorKind::InvalidInput => STATUS_BAD_REQUEST,
                _ => STATUS_UNAVAILABLE,
            };
            Response {
                correlation_id: request.correlation_id,
                schema_id,
                payload: Vec::new(),
                status,
                error_code: Some("database_unavailable".to_owned()),
                error_message: Some(error.to_string()),
                retryable: true,
            }
        }
    }
}

fn component(configured: bool, healthy: bool) -> Value {
    json!({"configured": configured, "healthy": !configured || healthy})
}

/// The online backup component carries the typed last-epoch outcome and its
/// recency beside driver liveness, so a manager sees a failed or interrupted
/// backup (`lastOutcome` + timestamps) without reading the engine log or the
/// native storage's own metrics endpoint. Backup failure never flips `ready`.
fn online_backup_component(observer: Option<&OnlineBackupObserver>, healthy: bool) -> Value {
    let configured = observer.is_some();
    let mut payload = component(configured, healthy);
    if let Some(observer) = observer {
        let metrics = observer.metrics();
        payload["lastOutcome"] = json!(metrics.last_outcome);
        payload["epochInProgress"] = json!(metrics.epoch_in_progress);
        payload["epochsFailed"] = json!(metrics.epochs_failed);
        payload["epochsInterrupted"] = json!(metrics.epochs_interrupted);
        payload["lastSuccessUnixMs"] = json!(metrics.last_success_unix_ms);
        payload["lastFailureUnixMs"] = json!(metrics.last_failure_unix_ms);
        payload["lastInterruptionUnixMs"] = json!(metrics.last_interruption_unix_ms);
        payload["resumingInterruptedEpoch"] = json!(metrics.resuming_interrupted_epoch);
    }
    payload
}

/// Re-reads the search projection's current availability into the frozen
/// launch `resourceBudget` copy. Contention keeps the launch value: a busy
/// index mutex is not evidence about availability.
fn patch_live_search_budget(payload: &mut Value, observers: &ControlObservers) {
    if payload.get("resourceBudget").is_none() {
        return;
    }
    if let Some(projection) = &observers.search_projection {
        if let Ok(index) = projection.try_lock() {
            payload["resourceBudget"]["searchProjectionAvailable"] = json!(index.available());
        }
    }
}

fn health_payload(observers: &ControlObservers) -> Value {
    let listener_healthy = observers
        .listener
        .as_ref()
        .map(|observer| observer.metrics().is_ok())
        .unwrap_or(true);
    let maintenance_healthy = observers
        .maintenance
        .as_ref()
        .map(|observer| observer.require_healthy().is_ok())
        .unwrap_or(true);
    let packer_healthy = observers
        .packer
        .as_ref()
        .map(|observer| observer.require_healthy().is_ok())
        .unwrap_or(true);
    let online_gc_healthy = observers
        .online_gc
        .as_ref()
        .map(|observer| observer.require_healthy().is_ok())
        .unwrap_or(true);
    // The search projection's collector is a health component like the
    // authority's: a dead search GC silently stops search-index space
    // reclamation while every other component stays green.
    let search_gc_healthy = observers
        .search_gc
        .as_ref()
        .map(|observer| observer.require_healthy().is_ok())
        .unwrap_or(true);
    let online_backup_healthy = observers
        .online_backup
        .as_ref()
        .map(|observer| observer.require_healthy().is_ok())
        .unwrap_or(true);
    // The authority component reports CONTENTION health, not thread
    // liveness: a wedged holder leaves every driver thread alive and every
    // other component green while no admitted request can run. Continuous
    // contention past the wedge threshold is an outage by definition, so
    // it flips `ready` exactly like a dead driver (authority_watch.rs).
    let (authority_configured, authority_healthy, authority_contended_ms) = observers
        .authority_watch
        .as_ref()
        .map(|observer| {
            (
                true,
                observer.require_healthy().is_ok() && !observer.wedged(),
                observer.contended_milliseconds(),
            )
        })
        .unwrap_or((false, true, 0));
    let ready = listener_healthy
        && maintenance_healthy
        && packer_healthy
        && online_gc_healthy
        && search_gc_healthy
        && online_backup_healthy
        && authority_healthy;
    // A collector held by the owner's storage-reclaim task is healthy but
    // idle by the owner's choice; surface it so "disk full while ready"
    // is diagnosable from health alone.
    let mut online_gc_component = component(observers.online_gc.is_some(), online_gc_healthy);
    if observers.online_gc.is_some() {
        online_gc_component["held"] = json!(observers
            .online_gc
            .as_ref()
            .map(|observer| observer.metrics().held)
            .unwrap_or(false));
    }
    let mut payload = json!({
        "contract": SYSTEM_HEALTH_CONTRACT,
        "backend": "tofudb",
        "protocol": PROTOCOL_VERSION,
        "ready": ready,
        "resourceExhaustionReasons": crate::resource_exhaustion::resource_exhaustion_snapshot(),
        (tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY): 1,
        (tofu_contracts::coordinator_board::CAPABILITY): 1,
        (tofu_contracts::coordinator_deadline::CAPABILITY): 1,
        (tofu_contracts::coordinator_deadline::RECOVERY_CAPABILITY): 1,
        (tofu_contracts::coordinator_deadline::DUE_WITNESS_CAPABILITY): 1,
        (tofu_contracts::router_report_notice::CAPABILITY): 1,
        (tofu_contracts::coordinator_report::FILES_CAPABILITY): 1,
        "ownerScopedOrchestrationRoleChain": 1,
        "ownerScopedDesktopConnectionObservation": 1,
        "ownerScopedDesktopDeviceWaitSelector": 1,
        "ownerScopedOrchestrationFirstEdgeBranch": 1,
        "ownerScopedOrchestrationChecklistRole": 1,
        "ownerScopedOrchestrationFirstEdgeChecklist": 1,
        "components": {
            "listener": component(observers.listener.is_some(), listener_healthy),
            "maintenance": component(observers.maintenance.is_some(), maintenance_healthy),
            "backgroundPacker": component(observers.packer.is_some(), packer_healthy),
            "onlineGarbageCollector": online_gc_component,
            "searchGarbageCollector": component(observers.search_gc.is_some(), search_gc_healthy),
            "onlineBackup": online_backup_component(
                observers.online_backup.as_ref(),
                online_backup_healthy,
            ),
            "authority": component(authority_configured, authority_healthy),
        },
    });
    if authority_configured {
        payload["authorityContendedMilliseconds"] = json!(authority_contended_ms);
    }
    if let Some(durability) = observers.wal_durability {
        payload["walDurability"] = json!(durability);
    }
    if let Some(interval) = observers.wal_flush_interval_milliseconds {
        payload["walFlushIntervalMilliseconds"] = json!(interval);
    }
    if let Some(budget) = &observers.resource_budget {
        payload["resourceBudget"] = budget.clone();
    }
    patch_live_search_budget(&mut payload, observers);
    payload
}

/// Nonzero commit-stage totals, same source as the TOFU_DB_FSYNC_STATS
/// shutdown dump. Stages with no recorded observations are omitted. Fine-grained
/// read stages require request profiling; their absence does not mean no reads
/// occurred. Names are fixed in `fsync_stats::STAGE_NAMES`.
fn commit_stage_snapshot() -> Value {
    let stages = (0..fsync_stats::STAGE_NAMES.len())
        .map(|stage| {
            (
                fsync_stats::STAGE_NAMES[stage],
                fsync_stats::stage_calls(stage),
                fsync_stats::stage_nanos(stage),
                stage,
            )
        })
        .filter(|(_, calls, _, _)| *calls > 0)
        .map(|(stage, calls, total_nanos, index)| {
            let components = fsync_stats::COMPONENT_NAMES
                .iter()
                .enumerate()
                .filter_map(|(component, name)| {
                    let calls = fsync_stats::component_stage_calls(component, index);
                    (calls > 0).then(|| {
                        json!({"component": name, "calls": calls,
                        "totalNanos": fsync_stats::component_stage_nanos(component, index)})
                    })
                })
                .collect::<Vec<_>>();
            json!({"stage": stage, "calls": calls, "totalNanos": total_nanos,
                   "components": components})
        })
        .collect::<Vec<_>>();
    Value::Array(stages)
}

fn metrics_payload(observers: &ControlObservers) -> Value {
    let mut payload = json!({
        "contract": SYSTEM_METRICS_CONTRACT,
        "backend": "tofudb",
        "protocol": PROTOCOL_VERSION,
        "durability": fsync_stats::counters(),
        "commitStages": commit_stage_snapshot(),
        "historyPromotion": fsync_stats::history_promotion_snapshot(),
        "historyRouting": crate::history_payload::routing_metrics_snapshot(),
        "requestProfile": crate::request_profile::snapshot(),
        "resourceExhaustionReasons": crate::resource_exhaustion::resource_exhaustion_snapshot(),
    });
    if let Some(observer) = &observers.wal_write_buffer {
        payload[crate::generated_storage_v2::WAL_WRITE_BUFFER_METRICS_FIELD] =
            observer.write_buffer_metrics();
    }
    if let Some(observer) = &observers.blob_codec_pool {
        payload["blobCodecPool"] = observer.metrics();
    }
    if let Some(observer) = &observers.published_queries {
        payload["publishedReadView"] = observer.metrics();
    }
    if let Some(observer) = &observers.decoded_chunk_cache {
        payload["decodedBlobChunkCache"] =
            serde_json::to_value(observer.metrics()).unwrap_or_else(|_| json!({"available":false}));
    }
    if let Some(observer) = &observers.canonical_json_cache {
        payload["canonicalJsonProofCache"] =
            serde_json::to_value(observer.metrics()).unwrap_or_else(|_| json!({"available":false}));
    }
    if let Some(durability) = observers.wal_durability {
        payload["walDurability"] = json!(durability);
    }
    if let Some(observer) = &observers.listener {
        if let Ok(metrics) = observer.metrics() {
            payload["listener"] = serde_json::to_value(metrics)
                .unwrap_or_else(|_| json!({"error": "listener metrics encode failed"}));
        }
    }
    if let Some(observer) = &observers.maintenance {
        match observer.metrics() {
            Ok(metrics) => {
                payload["maintenance"] = serde_json::to_value(metrics)
                    .unwrap_or_else(|_| json!({"error": "maintenance metrics encode failed"}));
            }
            Err(_) => payload["maintenance"] = json!({"error": "maintenance metrics poisoned"}),
        }
    }
    if let Some(observer) = &observers.packer {
        match observer.metrics() {
            Ok(Some(metrics)) => {
                payload["backgroundPacker"] = serde_json::to_value(metrics)
                    .unwrap_or_else(|_| json!({"error": "packer metrics encode failed"}));
            }
            Ok(None) => payload["backgroundPacker"] = json!({"stopped": true}),
            Err(_) => payload["backgroundPacker"] = json!({"error": "packer metrics poisoned"}),
        }
        if let Some(pacing) = observer.pacing() {
            payload["backgroundPackerPacing"] = serde_json::to_value(pacing)
                .unwrap_or_else(|_| json!({"error": "packer pacing encode failed"}));
        }
    }
    if let Some(observer) = &observers.online_gc {
        payload["onlineGarbageCollector"] = serde_json::to_value(observer.metrics())
            .unwrap_or_else(|_| json!({"error": "online GC metrics encode failed"}));
    }
    if let Some(observer) = &observers.search_gc {
        payload["searchGarbageCollector"] = serde_json::to_value(observer.metrics())
            .unwrap_or_else(|_| json!({"error": "search GC metrics encode failed"}));
    }
    if let Some(observer) = &observers.online_backup {
        payload["onlineBackup"] = serde_json::to_value(observer.metrics())
            .unwrap_or_else(|_| json!({"error": "online backup metrics encode failed"}));
    }
    if let Some(observer) = &observers.authority_watch {
        payload["authority"] = json!({
            "contendedMilliseconds": observer.contended_milliseconds(),
            "wedged": observer.wedged(),
        });
    }
    if let Some(budget) = &observers.resource_budget {
        payload["resourceBudget"] = budget.clone();
    }
    patch_live_search_budget(&mut payload, observers);
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PROTOCOL_VERSION;

    fn control_request(operation: &str) -> Request {
        Request {
            correlation_id: [7; 16],
            deadline_unix_ms: 1_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: None,
            schema_id: 1,
            operation: operation.to_owned(),
            payload: Vec::new(),
        }
    }

    #[test]
    fn health_payload_without_observers_is_ready_and_reports_contract() {
        let request = control_request(SYSTEM_HEALTH_OPERATION);
        let response = respond(&request, 1, None);
        assert_eq!(response.status, 0);
        assert_eq!(response.correlation_id, request.correlation_id);
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["contract"], json!(SYSTEM_HEALTH_CONTRACT));
        assert_eq!(payload["backend"], json!("tofudb"));
        assert_eq!(payload["protocol"], json!(PROTOCOL_VERSION));
        assert_eq!(payload["ready"], json!(true));
        assert_eq!(
            payload["components"]["maintenance"],
            json!({"configured": false, "healthy": true})
        );
        assert_eq!(
            payload["resourceExhaustionReasons"]["contract"],
            json!(crate::generated_storage_v2::NATIVE_RESOURCE_EXHAUSTION_CONTRACT)
        );
        assert_eq!(
            payload["resourceExhaustionReasons"]["fixedCounterBytes"],
            72
        );
        assert_eq!(
            payload["resourceExhaustionReasons"]["counters"]
                .as_array()
                .unwrap()
                .len(),
            9
        );
    }

    #[test]
    fn metrics_payload_without_observers_reports_fixed_shape() {
        let request = control_request(SYSTEM_METRICS_OPERATION);
        let response = respond(&request, 1, None);
        assert_eq!(response.status, 0);
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["contract"], json!(SYSTEM_METRICS_CONTRACT));
        assert!(payload["durability"].is_object());
        assert_eq!(
            payload["historyPromotion"]["contract"],
            json!("tofudb.history-promotion/v1")
        );
        assert_eq!(payload["historyPromotion"]["fixedCounterBytes"], json!(32));
        assert_eq!(
            payload["historyRouting"]["contract"],
            json!("tofudb.history-routing/v1")
        );
        assert!(payload["historyRouting"]["sliceReads"].is_u64());
        assert!(payload["commitStages"].is_array());
        assert_eq!(
            payload["resourceExhaustionReasons"]["contract"],
            json!(crate::generated_storage_v2::NATIVE_RESOURCE_EXHAUSTION_CONTRACT)
        );
        assert_eq!(
            payload["resourceExhaustionReasons"]["fixedCounterBytes"],
            72
        );
        assert_eq!(
            payload["resourceExhaustionReasons"]["counters"]
                .as_array()
                .unwrap()
                .len(),
            9
        );
        assert!(payload.get("listener").is_none());
    }

    #[test]
    fn health_payload_honors_static_launch_fields() {
        let observers = ControlObservers {
            wal_durability: Some("normal"),
            wal_flush_interval_milliseconds: Some(10),
            resource_budget: Some(json!({"memoryCapacityBytes": 1024})),
            ..ControlObservers::default()
        };
        let request = control_request(SYSTEM_HEALTH_OPERATION);
        let response = respond(&request, 1, Some(&observers));
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["walDurability"], json!("normal"));
        assert_eq!(payload["walFlushIntervalMilliseconds"], json!(10));
        assert_eq!(
            payload["resourceBudget"],
            json!({"memoryCapacityBytes": 1024})
        );
    }

    #[test]
    fn health_payload_flips_ready_on_authority_wedge() {
        // 2026-09-21 FUSE brownout: every driver thread stayed alive and
        // every observer-handled component stayed green while one holder
        // wedged the authority for 13 minutes. The contention component
        // must flip `ready` exactly like a dead driver.
        let observers = ControlObservers {
            authority_watch: Some(AuthorityContentionObserver::for_test(60_000)),
            ..ControlObservers::default()
        };
        let request = control_request(SYSTEM_HEALTH_OPERATION);
        let response = respond(&request, 1, Some(&observers));
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["ready"], json!(false));
        assert_eq!(
            payload["components"]["authority"],
            json!({"configured": true, "healthy": false})
        );
        let contended = payload["authorityContendedMilliseconds"].as_u64().unwrap();
        assert!(contended >= 59_000, "contended={contended}");
    }

    #[test]
    fn health_payload_reports_contention_below_the_wedge_threshold() {
        let observers = ControlObservers {
            authority_watch: Some(AuthorityContentionObserver::for_test(500)),
            ..ControlObservers::default()
        };
        let request = control_request(SYSTEM_HEALTH_OPERATION);
        let response = respond(&request, 1, Some(&observers));
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["ready"], json!(true));
        assert_eq!(
            payload["components"]["authority"],
            json!({"configured": true, "healthy": true})
        );
        assert!(payload["authorityContendedMilliseconds"].as_u64().unwrap() >= 400);
    }

    #[test]
    fn health_reports_a_held_collector_and_a_dead_search_collector() {
        use crate::authority_gc_online::{OnlineGarbageCollectionObserver, OnlineGarbageCollector};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let budget = crate::authority_gc::AuthorityGarbageCollectionBudget::conservative;
        let collector = OnlineGarbageCollector::new(budget());
        collector.note_held(true);
        let held = OnlineGarbageCollectionObserver::for_test(
            collector.handle(),
            Arc::new(AtomicBool::new(false)),
        );
        let search_collector = OnlineGarbageCollector::new(budget());
        let dead_search = OnlineGarbageCollectionObserver::for_test(
            search_collector.handle(),
            Arc::new(AtomicBool::new(true)),
        );
        let observers = ControlObservers {
            online_gc: Some(held),
            search_gc: Some(dead_search),
            ..ControlObservers::default()
        };
        let request = control_request(SYSTEM_HEALTH_OPERATION);
        let response = respond(&request, 1, Some(&observers));
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(payload["ready"], json!(false));
        assert_eq!(
            payload["components"]["onlineGarbageCollector"],
            json!({"configured": true, "healthy": true, "held": true})
        );
        assert_eq!(
            payload["components"]["searchGarbageCollector"],
            json!({"configured": true, "healthy": false})
        );
    }

    #[test]
    fn health_rereads_search_availability_instead_of_the_launch_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let projection = crate::turn_search_projection::TurnSearchProjection::open_or_defer(
            directory.path(),
            1 << 20,
            uuid::Uuid::new_v4(),
        )
        .unwrap();
        let observers = ControlObservers {
            resource_budget: Some(json!({"searchProjectionAvailable": true})),
            search_projection: Some(std::sync::Arc::new(std::sync::Mutex::new(projection))),
            ..ControlObservers::default()
        };
        let request = control_request(SYSTEM_HEALTH_OPERATION);
        let response = respond(&request, 1, Some(&observers));
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        // The deferred handle has not opened its index yet, so the live
        // answer overrides the stale launch-time `true`.
        assert_eq!(
            payload["resourceBudget"]["searchProjectionAvailable"],
            json!(false)
        );
    }

    #[test]
    fn only_the_two_control_names_are_intercepted() {
        assert!(is_control_operation(SYSTEM_HEALTH_OPERATION));
        assert!(is_control_operation(SYSTEM_METRICS_OPERATION));
        assert!(!is_control_operation("system.reclaim"));
        assert!(!is_control_operation("conversation.list"));
    }
}
