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

use serde_json::Value;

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
}
