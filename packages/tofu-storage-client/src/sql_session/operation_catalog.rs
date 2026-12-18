pub(super) fn paper_library_read(operation: &str) -> bool {
    matches!(
        operation,
        "paper.library.list"
            | "paper.library.summaries"
            | "paper.library.get"
            | "paper.library.reader"
            | "paper.library.inputs"
    )
}

pub(super) fn paper_cache_read(operation: &str) -> bool {
    matches!(
        operation,
        "paper.report.reopen"
            | "paper.library.identity"
            | "paper.podcast.get"
            | "paper.document.resolve"
            | "paper.document.get"
    )
}

pub(super) fn paper_library_or_document_write(operation: &str) -> bool {
    matches!(
        operation,
        "paper.library.put"
            | "paper.library.delete"
            | "paper.document.register"
            | "paper.document.reading"
    )
}

pub(super) fn paper_podcast_write(operation: &str) -> bool {
    operation == "paper.podcast.upsert"
}

pub(super) fn conversation_lifecycle_write(operation: &str) -> bool {
    matches!(
        operation,
        "conversation.delete"
            | "conversation.restore"
            | "conversation.clone"
            | "conversation.metadata.update"
            | "conversation.settings.update"
            | "turn.recover"
    )
}

pub(super) fn requires_specialized_or_unscoped_transport(operation: &str) -> bool {
    operation.starts_with("automation.")
        || matches!(
            operation,
            // Capability-gated operations handled above; must not bypass version gates.
            "tenant.user.get"
                | "billing.wallet.get"
                | "billing.ledger.find"
                | "billing.wallet.apply"
                | "billing.wallet.settle"
                | "turn.compact"
                | "turn.event.record"
                | "turn.event.record_batch"
                | "model_continuation.get"
                | "turn.context.read"
                | "worker_job.active.list"
                | "worker_job.claim_horizon"
                | "worker_job.claim_state"
                | "worker_job.enqueue"
                | "worker_job.claim_next"
                | "worker_job.defer"
                | "worker_job.heartbeat"
                | "worker_job.request_cancel"
                | "worker_job.complete"
                | "turn.attempt.start"
                // Shared KV / plugin tables require namespace/manifest proofs above.
                | "record.list"
                | "record.put"
                | "record.delete"
                | "record.device_policy_commit"
                | "plugin.register"
                | "plugin.manifest.get"
                // Account, credential, and billing operations require explicit scopes/proofs.
                | "credential.update"
                | "credential.authenticate"
                | "credential.identify"
                | "credential.create_if_owner_empty"
                | "tenant.user.create"
                | "tenant.user.list"
                | "tenant.user.patch"
                | "tenant.user.authentication"
                | "tenant.user.record_login"
                | "tenant.user.set_role"
                | "tenant.user.set_status"
                | "billing.ledger.append"
                | "billing.ledger.list"
                | "billing.ledger.recompute"
                | "billing.payment.bind"
                | "billing.payment.find"
                | "billing.payment.list"
                | "billing.payment.record"
                | "billing.payment.settle"
                | "billing.redeem_code.apply"
                | "billing.redeem_codes.list"
                | "billing.redeem_codes.mint"
                | "billing.reserve.stale"
                // Operations with explicit field/CAS/owner-control gates above.
                | "scheduler.task.delete"
                | "scheduler.task.update"
                | "timer.create"
                | "timer.poll.commit"
                | "timer.update"
                | "turn.attempt.create"
                | "turn.projection.update"
                | "turn.resume.plan.read"
                | "turn.timing_trace.list"
                | "event.append"
                | "event.append_batch"
                | "event.bounds"
                | "event.inspector_summary"
                | "event.list"
                | "event.latest"
                | "event.prune"
                | "task_results.checkpoint"
                | "task_results.abort"
                | "task_results.abort_requested"
                | "task_results.replay_get"
                | "task_results.summary_list"
                | "task_results.headless_replay_page"
                | "task_results.recover_running"
                | "task_results.recovery_pending"
                | "orchestration.run.create"
                | "orchestration.run.get"
                | "orchestration.run.list"
                | "orchestration.run.update_status"
                | "orchestration.event.page"
                | "orchestration.event.project"
                | "swarm.session.save"
                | "swarm.session.get"
                | "swarm.agents.page"
                | "integration.workspace.submit"
                | "integration.workspace.retry"
                | "integration.workspace.claim_next"
                | "knowledge.settings.patch"
                | "knowledge.asset.claim"
                | "knowledge.asset.update"
                | "knowledge.document.replace"
                | "knowledge.document.patch"
                | "queue.list"
                | "queue.enqueue"
                | "daily_cost.latest"
                | "conversation.diagnostic"
                // Global or cross-owner SQL handlers without a per-owner predicate in SQL.
                | "artifact.delete"
                | "artifact.pin"
                | "artifact.versions"
                | "command.receipt.prune"
                | "conversation.trash.prune"
                | "integration.workspace.delivery_action_page"
                | "integration.workspace.delivery_page"
                | "integration.workspace.get_integrating"
                | "integration.workspace.peek_ready"
                | "integration.workspace.mark_failed"
                | "integration.workspace.mark_merged"
                | "integration.workspace.quarantine"
                | "integration.workspace.requeue"
                | "knowledge.enrichment.owners"
                | "log_aggregate.flush"
                | "log_aggregate.query"
                | "orchestration.run.retire_interrupted_all"
                | "paper.podcast.mark_interrupted"
                | "project_brain.cutover"
                | "project_brain.cutover.status"
                | "project_brain.recovery.snapshot"
                | "queue.autopilot.list_all"
                | "queue.conversations.list_all"
                | "queue.reap"
                | "rate_limit.record_and_check"
                | "scheduler.task.list_all"
                | "swarm.agent.append"
                | "swarm.agent.checkpoint.mark"
                | "swarm.agent.save"
                | "swarm.agent.state.get"
                | "swarm.agents.acknowledge_results"
                | "swarm.agents.mark_delivered"
                | "swarm.resumable.list"
                | "swarm.session.delete"
                | "swarm.session.delete_exact"
                | "swarm.session.lifecycle.get"
                | "swarm.session.quarantine_ownerless"
                | "swarm.session.terminate"
                | "timer.active.list_all"
                | "tool_result_artifact.prune"
                | "turn.attempt.dispatchable.list"
                | "turn.cleanup"
                | "turn.events.prune"
                | "turn.recover"
                | "turn.search.backfill"
                | "turn.sync.prune"
        )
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
