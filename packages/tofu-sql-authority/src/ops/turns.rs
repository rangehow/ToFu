//! `operation_domains/turns`: conversation turn, attempt, sync and raw
//! archive operations, structured like `operations_pkg/_turns_*.py`.
//!
//! Cross-domain steps run in the same Session: background receipt removal
//! calls the queue domain's `queue.injection.ack` handler, the task-start
//! subscription probe calls the core domain's `record.list` handler.

use super::{register as add, OperationSpec, Registry};

mod archives;
mod automation;
mod background;
mod branch;
mod context;
pub(crate) mod coordinator_board;
pub(crate) mod coordinator_deadline;
pub(crate) mod coordinator_report;
mod core;
mod dispatch;
mod events;
pub(crate) mod head;
pub(crate) mod ledger;
mod lifecycle;
pub(crate) mod normalize;
mod pages;
pub(crate) mod patch;
pub(super) mod project_birth;
mod pyjson;
pub(super) mod read;
pub(crate) mod recover;
mod replay;
mod router_report_notice;
mod segments;
pub(super) use segments::projection_with_stable_segments;
mod stale_rebase;
mod start;
mod trace;
mod visible;
mod worker;
pub(crate) use worker::{current_main_attempt, owner_worker_can_settle, require_owner_publication_claim};
pub(crate) use write::lane_has_live_attempt;
mod write;

use self::core::turn_change_capture as capture;
pub(crate) use self::core::{append_conversation_change, stored_object, turn_status_and_settlement};

pub(crate) fn append_settled_with_change(
    session: &crate::session::Session<'_>,
    payload: &crate::payload::Payload,
) -> crate::error::OpResult<serde_json::Value> {
    let result = write::turn_append_settled(session, payload)?;
    capture(session, "turn.append_settled", payload, result)
}

const HEADER_PAGE_ROWS: i64 = 1000;

pub fn register(registry: &mut Registry) {
    add(
        registry,
        tofu_contracts::coordinator_report::PUBLISH_OPERATION,
        OperationSpec::command(true, coordinator_report::publish),
    );
    add(
        registry,
        tofu_contracts::router_report_notice::DELIVER_OPERATION,
        OperationSpec::command(true, router_report_notice::deliver),
    );
    add(registry, "turn.create_pair", OperationSpec::command(false, write::turn_create_pair).with_after(capture));
    add(registry, "turn.queue.activate", OperationSpec::command(false, write::turn_queue_activate).with_after(capture));
    add(registry, "turn.queue.cancel", OperationSpec::command(false, write::turn_queue_cancel).with_after(capture));
    add(registry, "turn.steer.commit", OperationSpec::command(true, write::turn_steer_commit).with_after(capture));
    add(registry, "turn.append_settled", OperationSpec::command(true, write::turn_append_settled).with_after(capture));
    add(registry, "turn.attempt.claim", OperationSpec::command(false, write::turn_attempt_claim));
    add(registry, "turn.attempt.create", OperationSpec::command(false, write::turn_attempt_create).with_after(capture));
    add(
        registry,
        "turn.projection.update",
        OperationSpec::command(false, write::turn_projection_update).with_after(capture),
    );
    add(registry, "raw_archive.put", OperationSpec::command(false, archives::raw_archive_put));
    add(registry, "raw_archive.list", OperationSpec::query(archives::raw_archive_list));
    add(registry, "raw_archive.read", OperationSpec::query(archives::raw_archive_read));
    add(
        registry,
        "turn.related.announce",
        OperationSpec::command(false, start::turn_related_announce).with_after(capture),
    );
    add(registry, "turn.branch.create", OperationSpec::command(false, branch::turn_branch_create).with_after(capture));
    add(registry, "turn.branch.delete", OperationSpec::command(true, branch::turn_branch_delete).with_after(capture));
    add(registry, "turn.compact", OperationSpec::command(true, lifecycle::turn_compact).with_after(capture));
    add(registry, "turn.delete", OperationSpec::command(true, lifecycle::turn_delete).with_after(capture));
    add(registry, "turn.recover", OperationSpec::command(false, recover::turn_recover).with_after(capture));
    add(registry, "turn.cleanup", OperationSpec::command(true, lifecycle::turn_cleanup));
    add(registry, "turn.search.backfill", OperationSpec::command(false, self::core::turn_search_backfill));
    add(registry, "turn.attempt.bind", OperationSpec::command(false, start::turn_attempt_bind).with_after(capture));
    add(registry, "turn.attempt.start", OperationSpec::command(false, start::turn_attempt_start).with_after(capture));
    add(
        registry,
        "turn.attempt.dispatch_worker",
        OperationSpec::command(false, dispatch::turn_attempt_dispatch_worker).with_after(capture),
    );
    add(
        registry,
        "turn.event.record",
        OperationSpec::command(false, events::turn_event_record).with_after(capture).with_receipt_when_true("terminal"),
    );
    add(
        registry,
        "turn.event.record_batch",
        OperationSpec::command(false, events::turn_event_record_batch).with_after(capture),
    );
    add(registry, "turn.visible.sync", OperationSpec::command(false, visible::turn_visible_sync).with_after(capture));
    add(registry, "turn.context.read", OperationSpec::query(context::read_model_context));
    add(registry, "turn.perception.record", OperationSpec::command(false, events::turn_perception_record));
    add(registry, "turn.get", OperationSpec::query(read::turn_get));
    add(registry, "turn.resume.plan.read", OperationSpec::query(read::turn_resume_plan_read));
    add(registry, "turn.image.get", OperationSpec::query(read::turn_image_get));
    add(registry, "turn.projection.page", OperationSpec::query(read::turn_projection_page_op));
    add(registry, "turn.exists", OperationSpec::query(self::core::turn_exists));
    add(registry, "turn.list", OperationSpec::query(read::turn_list));
    add(registry, "turn.list_delta", OperationSpec::query(read::turn_list_delta));
    add(registry, "turn.sync.snapshot", OperationSpec::query(read::turn_sync_snapshot));
    add(registry, "turn.timing_trace.get", OperationSpec::query(read::turn_timing_trace_get));
    add(registry, "turn.timing_trace.list", OperationSpec::query(read::turn_timing_trace_list));
    add(registry, "turn.sync.round_directory", OperationSpec::query(read::turn_sync_round_directory));
    add(registry, "turn.sync.page", OperationSpec::query(read::turn_sync_page));
    add(registry, "turn.sync.changes", OperationSpec::query(read::turn_sync_changes));
    add(registry, "turn.sync.prune", OperationSpec::command(false, read::turn_sync_prune));
    add(registry, "turn.attempt.get", OperationSpec::query(read::attempt_get));
    add(registry, "turn.attempt.dispatchable.list", OperationSpec::query(read::attempt_dispatchable_list));
    add(registry, "turn.revision", OperationSpec::query(read::turn_revision));
    add(registry, "turn.events.list", OperationSpec::query(read::turn_events));
    add(registry, "turn.events.prune", OperationSpec::command(false, read::turn_events_prune));
    add(registry, "turn.compaction.load_slice", OperationSpec::query(ledger::turn_compaction_load_slice));
    add(registry, "turn.compaction.seal_episode", OperationSpec::command(true, ledger::turn_compaction_seal_episode));
    add(registry, "turn.compaction.seal_era", OperationSpec::command(true, ledger::turn_compaction_seal_era));
    add(registry, "turn.frame.fold", OperationSpec::command(true, ledger::turn_frame_fold));
    add(registry, "turn.ledger.append_group", OperationSpec::command(true, ledger::turn_ledger_append_group));
    add(registry, "turn.ledger.compile_view", OperationSpec::query(ledger::turn_ledger_compile_view));
    add(registry, "turn.ledger.recall_span", OperationSpec::query(ledger::turn_ledger_recall_span));
    add(registry, "turn.rule_board.mutate", OperationSpec::command(true, ledger::turn_rule_board_mutate));
}

/// Inspect only the deleting owner's persistent human Turn projections.
pub(super) fn has_owned_document_attachment(
    session: &crate::session::Session<'_>,
    owner: i64,
    document_id: &str,
    digest: &str,
) -> crate::error::OpResult<bool> {
    let mut cursor = String::new();
    loop {
        let ids = session.fetch_all(
            "SELECT turn_id FROM storage_conversation_turns WHERE user_id=? AND actor='human' \
             AND turn_id>? ORDER BY turn_id LIMIT ?",
            &crate::params![owner, &cursor, HEADER_PAGE_ROWS],
        )?;
        for identity in &ids {
            cursor = identity.text("turn_id");
            let row = session.fetch_one(
                "SELECT * FROM storage_conversation_turns WHERE user_id=? AND turn_id=? AND actor='human'",
                &crate::params![owner, &cursor],
            )?;
            if let Some(row) = row {
                let projection = head::projection_map(session, &row)?;
                if tofu_contracts::document_attachments::references_document(&projection, document_id, digest) {
                    return Ok(true);
                }
            }
        }
        if (ids.len() as i64) < HEADER_PAGE_ROWS {
            return Ok(false);
        }
    }
}
