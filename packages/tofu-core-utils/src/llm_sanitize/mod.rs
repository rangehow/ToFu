//! Pure-Rust `llm_sanitize` domain module.
//!
//! Owns canonical message field filtering, text-block whitespace normalization,
//! tool-call wire-shape healing and occurrence-local orphan/adjacency repair,
//! structural empty-row and same-role merge fixes, and content-free
//! transformation lineage helpers.

mod fields;
mod lineage;
mod messages;
mod py_compat;
mod text_blocks;
mod toolcalls;

pub use toolcalls::repair_tool_call_maps;

use serde_json::Value;

/// Reconstruct provider-neutral wire messages from stored evidence. Route
/// selection and live context acquisition belong to the execution owner.
///
/// Runs `strip_non_api_fields_messages` LAST so replay-bearing fields
/// (reasoning/tool metadata) remain intact during empty-assistant filtering
/// and same-role merging before final API wire projection.
pub fn reconstruct_snapshot_messages(messages: &[Value]) -> Vec<Value> {
    let mut clean: Vec<Value> = messages.to_vec();
    let (updates, _, _) = messages::plan_strip_empty_text_blocks(&clean);
    for update in updates {
        let Some(index) = update["index"].as_u64().map(|idx| idx as usize) else {
            continue;
        };
        let Some(obj) = clean.get_mut(index).and_then(Value::as_object_mut) else {
            continue;
        };
        match update["action"].as_str() {
            Some("pop_content") => {
                obj.remove("content");
            }
            Some("set_content") => {
                obj.insert("content".to_owned(), update["content"].clone());
            }
            _ => {}
        }
    }
    let (clean, _) = toolcalls::fix_tool_call_wire_shape(clean);
    let clean = toolcalls::repair_adjacent_tool_runs(&clean);
    let (clean, _) = messages::drop_empty_assistant_messages(&clean);
    let mut clean = messages::merge_consecutive_same_role(&clean).merged;
    let (fixes, _, _) = messages::find_empty_user_message_fixes(&clean);
    for fix in fixes {
        if let Some(index) = fix["index"].as_u64().map(|i| i as usize) {
            if let Some(msg) = clean.get_mut(index) {
                msg["content"] = fix["placeholder"].clone();
            }
        }
    }
    let (stripped, _, _) = fields::strip_non_api_fields_messages(&clean, false);
    stripped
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
        let res = text_blocks::op_normalize_text_blocks(&json!({
            "blocks": [
                {"type": "text", "text": "A"},
                {"type": "text", "text": " "},
                {"type": "text", "text": "B"},
                {"type": "text", "text": "\n", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "\t"},
                {"type": "text", "text": "C"}
            ],
            "track_positions": true
        }))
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
        let res = fields::op_strip_non_api_fields(&json!({
            "messages": [
                {"role": "user", "content": "hi", "_isMeta": true, "toolRounds": []},
                "corrupt"
            ],
            "carry_same_role_seam_hints": true
        }))
        .expect("strip");
        assert_eq!(
            res["messages"],
            json!([{"role": "user", "content": "hi", "_tofuSameRoleSeam": true}])
        );
        assert_eq!(res["dropped_messages"], json!(1));
        assert_eq!(res["stripped_keys"], json!(["_isMeta", "toolRounds"]));
    }

    #[test]
    fn receipts_claim_each_occurrence_once_in_declaration_order() {
        let healed = toolcalls::op_fix_tool_call_wire_shape(&json!({"messages": [
            {"role":"assistant","tool_calls":[{"id":"a"},{"id":"b"},{"id":"a"},{"id":"c"}]},
            {"role":"tool","tool_call_id":"c"},
            {"role":"tool","tool_call_id":"a"},
            {"role":"tool"},
            {"role":"tool","tool_call_id":"a"},
            {"role":"tool","tool_call_id":"c"},
            {"role":"assistant","tool_calls":[{"id":true}]},
            {"role":"tool","tool_call_id":true}
        ]}))
        .unwrap();
        let rows = &healed["messages"];
        let calls = &rows[0]["tool_calls"];
        assert_ne!(calls[0]["id"], calls[2]["id"]);
        for (i, call) in [3, 0, 1, 2].into_iter().enumerate() {
            assert_eq!(rows[i + 1]["tool_call_id"], calls[call]["id"]);
        }
        assert_eq!(rows[6]["tool_call_id"], "True");
        assert_eq!(healed["stats"]["paired_tid"], 1);
        assert_eq!(healed["stats"]["dropped_tool"], 1);
    }

    #[test]
    fn reverse_order_receipts_keep_their_ids() {
        let calls: Vec<_> = (0..1024).map(|i| json!({"id":i})).collect();
        let mut messages = vec![json!({"role":"assistant","tool_calls":calls})];
        messages.extend(
            (0..calls.len())
                .rev()
                .map(|i| json!({"role":"tool","tool_call_id":i})),
        );
        let healed = toolcalls::op_fix_tool_call_wire_shape(&json!({"messages":messages})).unwrap();
        let rows = healed["messages"].as_array().unwrap();
        assert_eq!(rows.len(), calls.len() + 1);
        for (i, row) in rows[1..].iter().rev().enumerate() {
            assert_eq!(row["tool_call_id"], i.to_string());
        }
    }

    #[test]
    fn toolcalls_heal_and_occurrence_pair() {
        let healed = toolcalls::op_fix_tool_call_wire_shape(&json!({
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
        }))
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
        let res = messages::op_merge_consecutive_same_role(&json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "carrier", "_tofuSameRoleSeam": true},
                {"role": "user", "content": "第一句"},
                {"role": "user", "content": "第二句"}
            ]
        }))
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
    fn reconstruct_snapshot_messages_repairs_full_pipeline_end_to_end() {
        let raw = vec![
            json!({"role": "system", "content": "You are helpful.", "_internal": 1}),
            json!({"role": "user", "content": [{"type": "text", "text": "   "}]}),
            json!({"role": "assistant", "content": "   ", "_internalFlag": true}),
            json!({
                "role": "assistant",
                "content": "  ",
                "tool_calls": [
                    {"id": 12345, "function": {"name": "a".repeat(80), "arguments": {"k": "v"}}}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "12345", "content": ""}),
            json!({"role": "tool", "tool_call_id": "orphan-id", "content": "dropped orphan"}),
            json!({"role": "user", "content": "part 1"}),
            json!({"role": "user", "content": [{"type": "text", "text": "part 2"}]}),
        ];

        let clean = reconstruct_snapshot_messages(&raw);
        // Expected roles: system, user (placeholder), assistant (with healed tool_call, no blank content),
        // tool (with [empty tool result] placeholder, orphan dropped), merged user (array blocks).
        let roles: Vec<&str> = clean.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "user"]);
        assert!(clean[0].get("_internal").is_none());
        assert_eq!(clean[1]["content"], "[empty message]");
        assert!(clean[2].get("content").is_none());
        let tc = &clean[2]["tool_calls"][0];
        assert_eq!(tc["id"], "12345");
        assert_eq!(tc["type"], "function");
        assert_eq!(tc["function"]["name"].as_str().unwrap().len(), 64);
        assert_eq!(clean[3]["content"], "[empty tool result]");
        // Merged consecutive user messages combine string + array content into array blocks
        let merged_blocks = clean[4]["content"].as_array().unwrap();
        assert_eq!(merged_blocks.len(), 2);
        assert_eq!(merged_blocks[0]["text"], "part 1");
        assert_eq!(merged_blocks[1]["text"], "part 2");
    }

    #[test]
    fn strip_empty_text_blocks_updates_lineage_spans_and_ghost_drop_preserves_replay_fields() {
        let msgs = vec![
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "   "},
                    {"type": "text", "text": "hello"},
                ],
                "_contextLineageSpans": [
                    {"part": 0, "start": 0, "end": 3, "spanHash": "old0"},
                    {"part": 1, "start": 0, "end": 5, "spanHash": "keep1"},
                ]
            }),
            json!({
                "role": "assistant",
                "content": "",
                "reasoning_content": "thought",
            }),
            json!({
                "role": "assistant",
                "content": [{"type": "text", "text": " \n "}],
            }),
        ];
        let (updates, stripped, locations) = messages::plan_strip_empty_text_blocks(&msgs);
        assert_eq!(stripped, 2);
        assert_eq!(locations.len(), 2);
        assert_eq!(updates[0]["action"], "set_content");
        // Dropped span 0 gets cleared spanHash; span 1 is reindexed to part 0
        assert_eq!(updates[0]["spans"][0]["spanHash"], "");
        assert_eq!(updates[0]["spans"][1]["part"], 0);

        let (kept, dropped) = messages::drop_empty_assistant_messages(&msgs);
        assert_eq!(dropped, 1);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1]["reasoning_content"], "thought");

        // Adjacent assistant messages with replay fields or mismatched names do NOT merge
        let barrier = messages::merge_consecutive_same_role(&[
            json!({"role": "assistant", "content": "a", "thinking_signature": "sig"}),
            json!({"role": "assistant", "content": "b"}),
            json!({"role": "user", "name": "alice", "content": "hi"}),
            json!({"role": "user", "name": "bob", "content": "yo"}),
        ]);
        assert_eq!(barrier.merged.len(), 4);

        // plan_strip_non_api_fields descriptors mode & text_blocks invalid payload error
        let plan = fields::op_strip_non_api_fields(&json!({
            "descriptors": [
                {"keys": ["role", "content", "_isObjectiveAnchor", "extra"], "private_truthy": ["_isObjectiveAnchor"]},
                "bad-non-object",
            ],
            "carry_same_role_seam_hints": true,
        }))
        .unwrap();
        assert_eq!(plan["entries"][0]["keep_keys"], json!(["role", "content"]));
        assert_eq!(plan["entries"][0]["add_seam_hint"], true);
        assert_eq!(
            plan["stripped_keys"],
            json!(["_isObjectiveAnchor", "extra"])
        );
        assert_eq!(plan["dropped_messages"], 1);

        let err =
            text_blocks::op_normalize_text_blocks(&json!({"blocks": "not-array"})).unwrap_err();
        assert_eq!(err.error_type, "TypeError");

        // py_compat::dumps_spaced_sorted sorts object keys deterministically
        assert_eq!(
            py_compat::dumps_spaced_sorted(&json!({"b": 1, "a": "x\n\"y"})),
            r#"{"a": "x\n\"y", "b": 1}"#
        );
    }

    #[test]
    fn reconstruct_snapshot_strips_non_api_fields_after_merge_and_normalization() {
        let raw = vec![
            json!({
                "role": "user",
                "content": "first",
                "_isObjectiveAnchor": true,
                "_privateTag": "drop-me"
            }),
            json!({
                "role": "user",
                "content": "second",
                "_privateTag": "drop-me-too"
            }),
            json!({
                "role": "assistant",
                "content": "",
                "_responses_items": [{"type": "reasoning", "id": "rs_1"}]
            }),
            json!({
                "role": "assistant",
                "content": "final answer"
            }),
        ];
        let clean = reconstruct_snapshot_messages(&raw);
        // Replay-bearing assistant turn must survive ghost drop and must NOT merge into next assistant turn.
        assert_eq!(clean.len(), 3);
        assert_eq!(clean[1]["role"], "assistant");
        assert_eq!(clean[2]["content"], "final answer");
        for msg in &clean {
            let obj = msg.as_object().unwrap();
            assert!(
                !obj.keys().any(|k| k.starts_with('_')),
                "reconstructed message leaked private field: {msg}"
            );
        }
    }
}
