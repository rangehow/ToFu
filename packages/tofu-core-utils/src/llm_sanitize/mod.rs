//! Pure-Rust `llm_sanitize` domain module.
//!
//! Owns canonical message field filtering, gateway blocked-term ZWSP
//! replacement, text-block whitespace normalization, tool-call wire-shape
//! healing and occurrence-local orphan/adjacency repair, structural empty-row
//! and same-role merge fixes, managed context-section scanning/withdrawal,
//! and content-free transformation lineage state transitions.

mod context_sections;
mod fields;
mod gateway;
mod lineage;
mod messages;
mod py_compat;
mod text_blocks;
mod toolcalls;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "ls_is_blank_text_block",
    "ls_normalize_text_blocks",
    "ls_strip_non_api_fields",
    "ls_strip_tool_calls",
    "ls_invisible_break",
    "ls_gateway_blocked_terms",
    "ls_replace_gateway_terms",
    "ls_sanitize_messages",
    "ls_mint_tool_call_id",
    "ls_fix_tool_call_wire_shape",
    "ls_repair_adjacent_tool_runs",
    "ls_fix_empty_user_messages",
    "ls_strip_empty_text_blocks",
    "ls_is_ghost_content",
    "ls_drop_empty_assistant_messages",
    "ls_is_synthetic_context_msg",
    "ls_merge_consecutive_same_role",
    "ls_canonical_section",
    "ls_block_content_hash",
    "ls_strip_to_body",
    "ls_scan_sections",
    "ls_remove_managed_section",
    "ls_span_hash",
    "ls_text_parts",
    "ls_slice_part_text",
    "ls_merge_spans",
    "ls_replace_spans",
    "ls_lineage_seed",
    "ls_lineage_observe",
    "ls_verify_lineage",
    "ls_projection_emit",
    "ls_projection_finish",
];

/// Reconstruct provider-neutral wire messages from stored evidence. Route
/// selection and live context acquisition belong to the execution owner.
pub fn reconstruct_snapshot_messages(messages: &[Value]) -> Vec<Value> {
    let (mut clean, _, _) = fields::strip_non_api_fields_messages(messages, true);
    let (updates, _, _) = messages::plan_strip_empty_text_blocks(&clean);
    for update in updates {
        let index = update["index"].as_u64().expect("generated update index") as usize;
        match update["action"].as_str() {
            Some("pop_content") => {
                clean[index].as_object_mut().unwrap().remove("content");
            }
            Some("set_content") => clean[index]["content"] = update["content"].clone(),
            _ => {}
        }
    }
    let (clean, _) = toolcalls::fix_tool_call_wire_shape(&clean);
    let (clean, _) = toolcalls::repair_adjacent_tool_runs(&clean);
    let (clean, _) = messages::drop_empty_assistant_messages(&clean);
    let mut clean = messages::merge_consecutive_same_role(&clean).merged;
    let (fixes, _, _) = messages::find_empty_user_message_fixes(&clean);
    for fix in fixes {
        let index = fix["index"].as_u64().expect("generated fix index") as usize;
        clean[index]["content"] = fix["placeholder"].clone();
    }
    clean
}

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "ls_is_blank_text_block" => text_blocks::op_is_blank_text_block(payload),
        "ls_normalize_text_blocks" => text_blocks::op_normalize_text_blocks(payload),
        "ls_strip_non_api_fields" => fields::op_strip_non_api_fields(payload),
        "ls_strip_tool_calls" => fields::op_strip_tool_calls(payload),
        "ls_invisible_break" => gateway::op_invisible_break(payload),
        "ls_gateway_blocked_terms" => gateway::op_gateway_blocked_terms(payload),
        "ls_replace_gateway_terms" => gateway::op_replace_gateway_terms(payload),
        "ls_sanitize_messages" => gateway::op_sanitize_messages(payload),
        "ls_mint_tool_call_id" => toolcalls::op_mint_tool_call_id(payload),
        "ls_fix_tool_call_wire_shape" => toolcalls::op_fix_tool_call_wire_shape(payload),
        "ls_repair_adjacent_tool_runs" => toolcalls::op_repair_adjacent_tool_runs(payload),
        "ls_fix_empty_user_messages" => messages::op_fix_empty_user_messages(payload),
        "ls_strip_empty_text_blocks" => messages::op_strip_empty_text_blocks(payload),
        "ls_is_ghost_content" => messages::op_is_ghost_content(payload),
        "ls_drop_empty_assistant_messages" => messages::op_drop_empty_assistant_messages(payload),
        "ls_is_synthetic_context_msg" => messages::op_is_synthetic_context_msg(payload),
        "ls_merge_consecutive_same_role" => messages::op_merge_consecutive_same_role(payload),
        "ls_canonical_section" => context_sections::op_canonical_section(payload),
        "ls_block_content_hash" => context_sections::op_block_content_hash(payload),
        "ls_strip_to_body" => context_sections::op_strip_to_body(payload),
        "ls_scan_sections" => context_sections::op_scan_sections(payload),
        "ls_remove_managed_section" => context_sections::op_remove_managed_section(payload),
        "ls_span_hash" => lineage::op_span_hash(payload),
        "ls_text_parts" => lineage::op_text_parts(payload),
        "ls_slice_part_text" => lineage::op_slice_part_text(payload),
        "ls_merge_spans" => lineage::op_merge_spans(payload),
        "ls_replace_spans" => lineage::op_replace_spans(payload),
        "ls_lineage_seed" => lineage::op_lineage_seed(payload),
        "ls_lineage_observe" => lineage::op_lineage_observe(payload),
        "ls_verify_lineage" => lineage::op_verify_lineage(payload),
        "ls_projection_emit" => lineage::op_projection_emit(payload),
        "ls_projection_finish" => lineage::op_projection_finish(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown llm_sanitize op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sha1_matches_fips_vectors() {
        assert_eq!(
            py_compat::sha1_hex(b""),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            py_compat::sha1_hex(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            py_compat::sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn python_whitespace_and_slicing_parity() {
        assert!(py_compat::py_blank(
            " \t\r\n\u{001c}\u{00a0}\u{2003}\u{3000}"
        ));
        assert!(!py_compat::py_blank("\u{200b}"));
        assert_eq!(py_compat::py_prefix("行🙂end", 2), "行🙂");
        assert_eq!(py_compat::py_char_slice("行🙂end", 1, 4), Some("🙂en"));
        assert_eq!(py_compat::py_char_slice("abc", 2, 1), None);
        assert_eq!(py_compat::py_char_slice("abc", 0, 4), None);
    }

    #[test]
    fn text_blocks_fold_and_respect_boundaries() {
        let mut state = RpcState::new();
        let res = dispatch(
            &mut state,
            "ls_normalize_text_blocks",
            &json!({
                "blocks": [
                    {"type": "text", "text": "A"},
                    {"type": "text", "text": " "},
                    {"type": "text", "text": "B"},
                    {"type": "text", "text": "\n", "cache_control": {"type": "ephemeral"}},
                    {"type": "text", "text": "\t"},
                    {"type": "text", "text": "C"}
                ],
                "track_positions": true
            }),
        )
        .expect("normalize");
        assert_eq!(
            res["blocks"],
            json!([
                {"type": "text", "text": "A "},
                {"type": "text", "text": "B"},
                {"type": "text", "text": "\tC"}
            ])
        );
        assert_eq!(res["positions"], json!([[0, 0, 0], [2, 1, 0], [5, 2, 1]]));
    }

    #[test]
    fn fields_strip_and_seam_hint() {
        let mut state = RpcState::new();
        let res = dispatch(
            &mut state,
            "ls_strip_non_api_fields",
            &json!({
                "messages": [
                    {"role": "user", "content": "hi", "_isMeta": true, "toolRounds": []},
                    "corrupt"
                ],
                "carry_same_role_seam_hints": true
            }),
        )
        .expect("strip");
        assert_eq!(
            res["messages"],
            json!([{"role": "user", "content": "hi", "_tofuSameRoleSeam": true}])
        );
        assert_eq!(res["dropped_messages"], json!(1));
        assert_eq!(res["stripped_keys"], json!(["_isMeta", "toolRounds"]));
    }

    #[test]
    fn gateway_zwsp_and_spans() {
        let mut state = RpcState::new();
        let broken =
            dispatch(&mut state, "ls_invisible_break", &json!({"term": "FLG"})).expect("break");
        assert_eq!(broken, json!("F\u{200b}LG"));

        let text = "request\n\nFLG 中文 event";
        let orig_hash = lineage::span_hash("FLG 中文 event");
        let res = dispatch(
            &mut state,
            "ls_replace_gateway_terms",
            &json!({
                "text": text,
                "part": 0,
                "spans": [{"source": 0, "part": 0, "start": 9, "end": 21, "spanHash": orig_hash}]
            }),
        )
        .expect("replace");
        assert_eq!(res["text"], json!("request\n\nF\u{200b}LG 中文 event"));
        assert_eq!(res["spans"][0]["start"], json!(9));
        assert_eq!(res["spans"][0]["end"], json!(22));
        assert_eq!(
            res["spans"][0]["spanHash"],
            json!(lineage::span_hash("F\u{200b}LG 中文 event"))
        );
    }

    #[test]
    fn toolcalls_heal_and_occurrence_pair() {
        let mut state = RpcState::new();
        let healed = dispatch(
            &mut state,
            "ls_fix_tool_call_wire_shape",
            &json!({
                "messages": [
                    {"role": "user", "content": "hi"},
                    {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"id": "reused", "type": "function", "function": {"name": "antml:thinking", "arguments": {"x": 1}}},
                            {"id": "reused", "function": {"name": "", "arguments": null}}
                        ]
                    },
                    {"role": "tool", "tool_call_id": "reused", "content": "r1"},
                    {"role": "tool", "tool_call_id": "reused", "content": "r2"},
                    {"role": "tool", "tool_call_id": "reused", "content": "dup"}
                ]
            }),
        )
        .expect("heal");
        let msgs = healed["messages"].as_array().expect("array");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[1]["tool_calls"][0]["id"], json!("reused"));
        assert_eq!(
            msgs[1]["tool_calls"][0]["function"]["name"],
            json!("antml_thinking")
        );
        assert_eq!(
            msgs[1]["tool_calls"][0]["function"]["arguments"],
            json!("{\"x\": 1}")
        );
        let second_id = msgs[1]["tool_calls"][1]["id"].as_str().expect("id");
        assert!(second_id.starts_with("call_"));
        assert_eq!(msgs[1]["tool_calls"][1]["type"], json!("function"));
        assert_eq!(
            msgs[1]["tool_calls"][1]["function"]["name"],
            json!("unnamed_tool_call")
        );
        assert_eq!(msgs[3]["tool_call_id"], json!(second_id));
        assert_eq!(healed["stats"]["dropped_tool"], json!(1));
    }

    #[test]
    fn merge_classifies_original_edges_and_drops_hint() {
        let mut state = RpcState::new();
        let res = dispatch(
            &mut state,
            "ls_merge_consecutive_same_role",
            &json!({
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": "carrier", "_tofuSameRoleSeam": true},
                    {"role": "user", "content": "第一句"},
                    {"role": "user", "content": "第二句"}
                ]
            }),
        )
        .expect("merge");
        assert_eq!(res["messages"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            res["messages"][1]["content"],
            json!("carrier\n\n第一句\n\n第二句")
        );
        assert!(res["messages"][1].get("_tofuSameRoleSeam").is_none());
        assert_eq!(res["expected"], json!(1));
        assert_eq!(res["unexpected"], json!(["#3/user text_chars=3"]));
    }

    #[test]
    fn context_sections_scan_and_withdraw() {
        let mut state = RpcState::new();
        let text = "lead <!-- tofu-context: padded :start -->\n[source: x]\nbody\n<!-- tofu-context: padded :end -->";
        let scanned =
            dispatch(&mut state, "ls_scan_sections", &json!({"text": text})).expect("scan");
        let rows = scanned.as_array().expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], json!(" padded "));
        assert_eq!(rows[0][1], json!("padded"));
        assert_eq!(
            rows[0][2],
            json!(context_sections::block_content_hash("padded", "body"))
        );
        assert_eq!(rows[0][3], json!(5));
        assert_eq!(rows[0][4], json!(text.chars().count()));

        let withdrawn = dispatch(
            &mut state,
            "ls_remove_managed_section",
            &json!({
                "message": {
                    "role": "user",
                    "content": "<!-- tofu-context:a:start -->\nA\n<!-- tofu-context:a:end -->\n<!-- tofu-context:b:start -->\nB\n<!-- tofu-context:b:end -->",
                    "_contextBlocks": [{"id": "a"}, {"id": "b"}]
                },
                "block_id": "a"
            }),
        )
        .expect("withdraw");
        assert_eq!(
            withdrawn["content"],
            json!("<!-- tofu-context:b:start -->\nB\n<!-- tofu-context:b:end -->")
        );
        assert_eq!(withdrawn["_contextBlocks"], json!([{"id": "b"}]));
    }

    #[test]
    fn all_op_names_have_ls_prefix() {
        assert!(!OP_NAMES.is_empty());
        for op in OP_NAMES {
            assert!(op.starts_with("ls_"), "missing ls_ prefix on {op}");
        }
    }
}
