//! SQL-session operation routing classification backed by
//! `contracts/storage_operations_v1.json` (`tofu_contracts::generated_storage_operations`).
//!
//! Unit tests enforce strict parity between every named operation in this
//! module and the generated contract catalog so no misspelled or retired
//! operation can silently drift.

const PAPER_LIBRARY_READ_OPS: &[&str] = &[
    "paper.library.get",
    "paper.library.inputs",
    "paper.library.list",
    "paper.library.reader",
    "paper.library.summaries",
];

const PAPER_CACHE_READ_OPS: &[&str] = &[
    "paper.document.get",
    "paper.document.resolve",
    "paper.library.identity",
    "paper.podcast.get",
    "paper.report.reopen",
];

const PAPER_LIBRARY_OR_DOCUMENT_WRITE_OPS: &[&str] = &[
    "paper.document.reading",
    "paper.document.register",
    "paper.library.delete",
    "paper.library.put",
];

const CONVERSATION_LIFECYCLE_WRITE_OPS: &[&str] = &[
    "conversation.clone",
    "conversation.delete",
    "conversation.metadata.update",
    "conversation.restore",
    "conversation.settings.update",
    "turn.recover",
];

/// Operations that require explicit capability-gated, namespace-verified,
/// version-checked, or cross-owner handlers rather than generic owner-scoped
/// SQL pass-through. Kept sorted for binary search and deterministic diffs.
const SPECIALIZED_OR_UNSCOPED_OPS: &[&str] = &[
    "artifact.delete",
    "artifact.pin",
    "artifact.versions",
    "billing.ledger.append",
    "billing.ledger.find",
    "billing.ledger.list",
    "billing.ledger.recompute",
    "billing.payment.bind",
    "billing.payment.find",
    "billing.payment.list",
    "billing.payment.record",
    "billing.payment.settle",
    "billing.redeem_code.apply",
    "billing.redeem_codes.list",
    "billing.redeem_codes.mint",
    "billing.reserve.stale",
    "billing.wallet.apply",
    "billing.wallet.get",
    "billing.wallet.settle",
    "command.receipt.prune",
    "conversation.diagnostic",
    "conversation.trash.prune",
    "credential.authenticate",
    "credential.create_if_owner_empty",
    "credential.identify",
    "credential.update",
    "daily_cost.latest",
    "event.append",
    "event.append_batch",
    "event.bounds",
    "event.inspector_summary",
    "event.latest",
    "event.list",
    "event.prune",
    "integration.workspace.claim_next",
    "integration.workspace.delivery_action_page",
    "integration.workspace.delivery_page",
    "integration.workspace.get_integrating",
    "integration.workspace.mark_failed",
    "integration.workspace.mark_merged",
    "integration.workspace.peek_ready",
    "integration.workspace.quarantine",
    "integration.workspace.requeue",
    "integration.workspace.retry",
    "integration.workspace.submit",
    "knowledge.asset.claim",
    "knowledge.asset.update",
    "knowledge.document.patch",
    "knowledge.document.replace",
    "knowledge.enrichment.owners",
    "knowledge.settings.patch",
    "log_aggregate.flush",
    "log_aggregate.query",
    "model_continuation.get",
    "orchestration.event.page",
    "orchestration.event.project",
    "orchestration.run.create",
    "orchestration.run.get",
    "orchestration.run.list",
    "orchestration.run.retire_interrupted_all",
    "orchestration.run.update_status",
    "paper.podcast.mark_interrupted",
    "plugin.manifest.get",
    "plugin.register",
    "project_brain.cutover",
    "project_brain.cutover.status",
    "project_brain.recovery.snapshot",
    "queue.autopilot.list_all",
    "queue.conversations.list_all",
    "queue.enqueue",
    "queue.list",
    "queue.reap",
    "rate_limit.record_and_check",
    "record.delete",
    "record.device_policy_commit",
    "record.list",
    "record.put",
    "scheduler.task.delete",
    "scheduler.task.list_all",
    "scheduler.task.update",
    "swarm.agent.append",
    "swarm.agent.checkpoint.mark",
    "swarm.agent.save",
    "swarm.agent.state.get",
    "swarm.agents.acknowledge_results",
    "swarm.agents.mark_delivered",
    "swarm.agents.page",
    "swarm.resumable.list",
    "swarm.session.delete",
    "swarm.session.delete_exact",
    "swarm.session.get",
    "swarm.session.lifecycle.get",
    "swarm.session.quarantine_ownerless",
    "swarm.session.save",
    "swarm.session.terminate",
    "task_results.abort",
    "task_results.abort_requested",
    "task_results.checkpoint",
    "task_results.headless_replay_page",
    "task_results.recover_running",
    "task_results.recovery_pending",
    "task_results.replay_get",
    "task_results.summary_list",
    "tenant.user.authentication",
    "tenant.user.create",
    "tenant.user.get",
    "tenant.user.list",
    "tenant.user.patch",
    "tenant.user.record_login",
    "tenant.user.set_role",
    "tenant.user.set_status",
    "timer.active.list_all",
    "timer.create",
    "timer.poll.commit",
    "timer.update",
    "tool_result_artifact.prune",
    "turn.attempt.create",
    "turn.attempt.dispatchable.list",
    "turn.attempt.start",
    "turn.cleanup",
    "turn.compact",
    "turn.context.read",
    "turn.event.record",
    "turn.event.record_batch",
    "turn.events.prune",
    "turn.projection.update",
    "turn.recover",
    "turn.resume.plan.read",
    "turn.search.backfill",
    "turn.sync.prune",
    "turn.timing_trace.list",
    "worker_job.active.list",
    "worker_job.claim_horizon",
    "worker_job.claim_next",
    "worker_job.claim_state",
    "worker_job.complete",
    "worker_job.defer",
    "worker_job.enqueue",
    "worker_job.heartbeat",
    "worker_job.request_cancel",
];

pub(super) fn paper_library_read(operation: &str) -> bool {
    PAPER_LIBRARY_READ_OPS.binary_search(&operation).is_ok()
}

pub(super) fn paper_cache_read(operation: &str) -> bool {
    PAPER_CACHE_READ_OPS.binary_search(&operation).is_ok()
}

pub(super) fn paper_library_or_document_write(operation: &str) -> bool {
    PAPER_LIBRARY_OR_DOCUMENT_WRITE_OPS
        .binary_search(&operation)
        .is_ok()
}

pub(super) fn paper_podcast_write(operation: &str) -> bool {
    operation == "paper.podcast.upsert"
}

pub(super) fn conversation_lifecycle_write(operation: &str) -> bool {
    CONVERSATION_LIFECYCLE_WRITE_OPS
        .binary_search(&operation)
        .is_ok()
}

pub(super) fn requires_specialized_or_unscoped_transport(operation: &str) -> bool {
    operation.starts_with("automation.")
        || SPECIALIZED_OR_UNSCOPED_OPS
            .binary_search(&operation)
            .is_ok()
}

pub(super) fn supported_kind(
    operation: &str,
    worker_owner_scope: bool,
    turn_event_owner_scope: bool,
    manual_compaction: bool,
) -> Option<&'static str> {
    use tofu_contracts::generated_storage_operations::{storage_operation, StorageOperationKind};

    match operation {
        "tenant.user.get" | "billing.wallet.get" | "billing.ledger.find" if manual_compaction => {
            Some("query")
        }
        "billing.wallet.apply" | "billing.wallet.settle" | "record.put" | "turn.compact"
            if manual_compaction =>
        {
            Some("command")
        }
        "turn.event.record" | "turn.event.record_batch" if turn_event_owner_scope => {
            Some("command")
        }
        "model_continuation.get" | "turn.context.read" if turn_event_owner_scope => Some("query"),
        "worker_job.active.list" | "worker_job.claim_horizon" | "worker_job.claim_state"
            if worker_owner_scope =>
        {
            Some("query")
        }
        "worker_job.enqueue"
        | "worker_job.claim_next"
        | "worker_job.defer"
        | "worker_job.heartbeat"
        | "worker_job.request_cancel"
        | "worker_job.complete"
        | "turn.attempt.start"
            if worker_owner_scope =>
        {
            Some("command")
        }
        "system.health" => Some("health"),
        "system.metrics" => Some("metrics"),
        "system.backup" => Some("command"),
        "system.integrity_check" | "system.preflight" | "system.baseline" => Some("maintenance"),
        "record.get" => Some("query"),
        _ => {
            if tofu_contracts::storage_protocol::native_only_storage_operation(operation).is_some()
                || requires_specialized_or_unscoped_transport(operation)
            {
                return None;
            }
            storage_operation(operation).map(|meta| match meta.kind {
                StorageOperationKind::Query => "query",
                StorageOperationKind::Command => "command",
                StorageOperationKind::Maintenance => "maintenance",
            })
        }
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use tofu_contracts::generated_storage_operations::{
        storage_operation, StorageOperationKind, STORAGE_OPERATIONS,
    };

    fn assert_strictly_sorted_and_contracted(label: &str, ops: &[&str]) {
        for pair in ops.windows(2) {
            assert!(
                pair[0] < pair[1],
                "{label} must be strictly sorted & deduplicated: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        for &op in ops {
            assert!(
                storage_operation(op).is_some(),
                "{label} names unknown/retired operation {op:?} absent from contracts/storage_operations_v1.json"
            );
        }
    }

    #[test]
    fn every_sql_session_catalog_table_is_sorted_unique_and_in_storage_contract() {
        assert_strictly_sorted_and_contracted("PAPER_LIBRARY_READ_OPS", PAPER_LIBRARY_READ_OPS);
        assert_strictly_sorted_and_contracted("PAPER_CACHE_READ_OPS", PAPER_CACHE_READ_OPS);
        assert_strictly_sorted_and_contracted(
            "PAPER_LIBRARY_OR_DOCUMENT_WRITE_OPS",
            PAPER_LIBRARY_OR_DOCUMENT_WRITE_OPS,
        );
        assert_strictly_sorted_and_contracted(
            "CONVERSATION_LIFECYCLE_WRITE_OPS",
            CONVERSATION_LIFECYCLE_WRITE_OPS,
        );
        assert_strictly_sorted_and_contracted(
            "SPECIALIZED_OR_UNSCOPED_OPS",
            SPECIALIZED_OR_UNSCOPED_OPS,
        );
        assert!(storage_operation("paper.podcast.upsert").is_some());
    }

    #[test]
    fn supported_kind_always_agrees_with_contract_operation_kind() {
        for meta in STORAGE_OPERATIONS {
            let expected = match meta.kind {
                StorageOperationKind::Query => "query",
                StorageOperationKind::Command => "command",
                StorageOperationKind::Maintenance => "maintenance",
            };
            for (worker, turn_event, manual) in [(false, false, false), (true, true, true)] {
                if let Some(kind) = supported_kind(meta.name, worker, turn_event, manual) {
                    assert_eq!(
                        kind, expected,
                        "supported_kind mismatch for {} (worker={worker}, turn_event={turn_event}, manual={manual})",
                        meta.name
                    );
                }
            }
        }
    }
}
