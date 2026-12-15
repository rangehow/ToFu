//! Pure-Rust channel outbox state machine, chunking, part reconciliation, and policy admission.

mod admission;
mod delivery_notices;
mod lifecycle;
mod part_planning;
mod parts_and_chunks;
mod reconcile;

use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str_or_empty};
use serde_json::{json, Value};

use admission::{op_build_enqueue_record, op_check_idempotency, op_prepare_enqueue};
use delivery_notices::*;
use lifecycle::*;
use part_planning::*;
use parts_and_chunks::merge_translated_text;
use reconcile::*;

pub use admission::{
    admission_decide, build_enqueue_record, check_idempotency, prepare_enqueue,
    require_bridge_check, EnqueuePlan, EnqueueRecordParams,
};
pub use delivery_notices::{delivery_text_check, DeliveryTextCheck};
pub use lifecycle::{
    transition_approve, transition_claim, transition_defer, transition_discard,
    transition_retry_unknown, transition_settle_send,
};
pub use part_planning::plan_execute_pass;
pub use parts_and_chunks::{
    attachment_binding, attachment_binding_matches, attachment_failure_text, chunk_ends,
    chunk_marker, chunk_text_slice, deferral_of, item_blocks, item_outcome, part_marker,
    resolve_sent_message, semantic_chunk_ends, semantic_chunk_slices, split_marker,
    DEFERRED_SEND_CODES, ROBOT_ECHO, TEXT_INDEX,
};
pub use reconcile::reconcile_text;

#[allow(clippy::too_many_lines)]
pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.outbox.require_bridge" => {
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "state": require_bridge_check(state, channel)? }))
        }
        "channels.outbox.part_marker" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            let index = py_int_or_zero(payload.get("index"));
            Ok(json!({ "marker": part_marker(item_id, index) }))
        }
        "channels.outbox.split_marker" => {
            let marker = py_str_or_empty(payload.get("marker"));
            let (id, idx) = split_marker(&marker);
            Ok(json!({ "item_id": id, "index": idx }))
        }
        "channels.outbox.chunk_ends" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value("limit must be a non-negative integer"))?
                as usize;
            Ok(json!({ "ends": chunk_ends(text, limit)? }))
        }
        "channels.outbox.chunk_text" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let chunks = payload
                .get("chunks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            Ok(json!({ "text": chunk_text_slice(text, chunks, index) }))
        }
        "channels.outbox.attachment_binding" => {
            Ok(json!({ "binding": attachment_binding(payload.get("account")) }))
        }
        "channels.outbox.attachment_binding_matches" => {
            let record = payload
                .get("record")
                .ok_or_else(|| RpcError::value("record required"))?;
            Ok(json!({ "matches": attachment_binding_matches(payload.get("account"), record) }))
        }
        "channels.outbox.attachment_failure_text" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            let title = payload
                .get("thread_title")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "text": attachment_failure_text(record, title) }))
        }
        "channels.outbox.blocks" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            Ok(json!({ "blocks": item_blocks(record) }))
        }
        "channels.outbox.outcome" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            let (state, error, part) = item_outcome(record)?;
            Ok(json!({ "state": state, "error": error, "part": part }))
        }
        "channels.outbox.deferral" => {
            let result = payload
                .get("result")
                .ok_or_else(|| RpcError::value("result required"))?;
            match deferral_of(result) {
                Some((code, retry)) => {
                    Ok(json!({ "deferred": true, "code": code, "retry_after_ms": retry }))
                }
                None => Ok(json!({ "deferred": false })),
            }
        }
        "channels.outbox.prepare_enqueue" => op_prepare_enqueue(payload),
        "channels.outbox.build_enqueue_record" => op_build_enqueue_record(payload),
        "channels.outbox.check_idempotency" => op_check_idempotency(payload),
        "channels.outbox.sent_message" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            let marker = py_str_or_empty(payload.get("marker"));
            let message_id = payload
                .get("message_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "result": resolve_sent_message(record, &marker, message_id, thread) }))
        }
        "channels.outbox.merge_translated_text" => {
            let item_text = payload
                .get("item_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let authored = payload
                .get("authored")
                .and_then(Value::as_str)
                .unwrap_or("");
            let translated = payload.get("translated").and_then(Value::as_str);
            Ok(json!({ "text": merge_translated_text(item_text, authored, translated) }))
        }
        "channels.outbox.transition_approve" => op_transition_approve(payload),
        "channels.outbox.transition_discard" => op_transition_discard(payload),
        "channels.outbox.transition_confirm_echo" => op_transition_confirm_echo(payload),
        "channels.outbox.transition_confirm_part" => op_transition_confirm_part(payload),
        "channels.outbox.transition_claim" => op_transition_claim(payload),
        "channels.outbox.transition_defer" => op_transition_defer(payload),
        "channels.outbox.transition_settle_send" => op_transition_settle_send(payload),
        "channels.outbox.reconcile_text" => op_reconcile_text(payload),
        "channels.outbox.transition_plan_chunks" => op_transition_plan_chunks(payload),
        "channels.outbox.transition_record_chunk" => op_transition_record_chunk(payload),
        "channels.outbox.transition_settle_chunks" => op_transition_settle_chunks(payload),
        "channels.outbox.reconcile_chunks" => op_reconcile_chunks(payload),
        "channels.outbox.transition_settle_parts" => op_transition_settle_parts(payload),
        "channels.outbox.transition_record_part" => op_transition_record_part(payload),
        "channels.outbox.transition_abandon" => op_transition_abandon(payload),
        "channels.outbox.apply_history" => op_apply_history(payload),
        "channels.outbox.transition_confirmation_read_failed" => {
            op_transition_confirmation_read_failed(payload)
        }
        "channels.outbox.transition_refuse_unsubmitted" => {
            op_transition_refuse_unsubmitted(payload)
        }
        "channels.outbox.wechat_reconcile_decision" => op_wechat_reconcile_decision(payload),
        "channels.outbox.prepare_first_plan" => op_prepare_first_plan(payload),
        "channels.outbox.prepare_retry_updates" => op_prepare_retry_updates(payload),
        "channels.outbox.acknowledged_wechat_part" => op_acknowledged_wechat_part(payload),
        "channels.outbox.transition_robot_texts" => op_transition_robot_texts(payload),
        "channels.outbox.transition_robot_posted" => op_transition_robot_posted(payload),
        "channels.outbox.robot_echo_match" => op_robot_echo_match(payload),
        "channels.outbox.delivery_text_check" => op_delivery_text_check(payload),
        "channels.outbox.transition_apply_delivery_text" => {
            op_transition_apply_delivery_text(payload)
        }
        "channels.outbox.unbound_file_check" => op_unbound_file_check(payload),
        "channels.outbox.transition_refuse_unbound_wechat" => {
            op_transition_refuse_unbound_wechat(payload)
        }
        "channels.outbox.transition_with_notes" => op_transition_with_notes(payload),
        "channels.outbox.transition_begin_part_submission" => {
            op_transition_begin_part_submission(payload)
        }
        "channels.outbox.transition_apply_prepare" => op_transition_apply_prepare(payload),
        "channels.outbox.plan_prepare_inputs" => op_plan_prepare_inputs(payload),
        "channels.outbox.pick_history_query" => op_pick_history_query(payload),
        "channels.outbox.transition_resume_wechat" => op_transition_resume_wechat(payload),
        "channels.outbox.transition_resume_parts" => op_transition_resume_parts(payload),
        "channels.outbox.plan_execute_pass" => op_plan_execute_pass(payload),
        "channels.outbox.announce_draft_plan" => op_announce_draft_plan(payload),
        "channels.outbox.announce_failure_plan" => op_announce_failure_plan(payload),
        "channels.outbox.settle_flags" => op_settle_flags(payload),
        "channels.outbox.part_send_action" => op_part_send_action(payload),
        _ => Err(RpcError::unknown_op(op)),
    }
}
