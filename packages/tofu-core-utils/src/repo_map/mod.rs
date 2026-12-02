//! Pure-Rust `repo_map` domain module.
//!
//! Owns Python definition extraction, tree-sitter tag finalization, file
//! discovery (`git`/`rg`/pruned walk), source reading with Python universal
//! newlines & reference-char bounding, identifier extraction/filtering,
//! extension/generated/test-path classification, weighted CSR PageRank
//! (`sumbd`) and reference-count fallback scoring, ranked map rendering with
//! reversible path escaping, and native stream protocol parsing/validation.

mod catalog;
mod outline;
mod python_tags;
mod rank;
mod render;
mod stream_protocol;
mod wire;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "rm_constants",
    "rm_is_generated",
    "rm_is_test_path",
    "rm_classify_extension",
    "rm_is_code_path",
    "rm_extract_python_tags",
    "rm_finalize_treesitter_tags",
    "rm_extract_identifiers",
    "rm_filter_identifiers",
    "rm_read_code_source",
    "rm_walk_files",
    "rm_list_files",
    "rm_filter_scan_files",
    "rm_pagerank_solve",
    "rm_build_rank_graph",
    "rm_sumbd_score",
    "rm_ensure_scores",
    "rm_fallback_scores",
    "rm_render_map",
    "rm_source_read_minimum",
    "rm_validate_stream_limits",
    "rm_limits_from_launch_policy",
    "rm_build_discovery_fallback_plan",
    "rm_stream_prepare_selection",
    "rm_stream_validate_row",
    "rm_stream_classify_eof",
    "rm_stream_frame_length",
    "rm_validate_owned_scope",
    "rm_validate_runtime_binding",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "rm_constants" => outline::op_constants(payload),
        "rm_is_generated" => outline::op_is_generated(payload),
        "rm_is_test_path" => outline::op_is_test_path(payload),
        "rm_classify_extension" => outline::op_classify_extension(payload),
        "rm_is_code_path" => outline::op_is_code_path(payload),
        "rm_extract_python_tags" => outline::op_extract_python_tags(payload),
        "rm_finalize_treesitter_tags" => outline::op_finalize_treesitter_tags(payload),
        "rm_extract_identifiers" => outline::op_extract_identifiers(payload),
        "rm_filter_identifiers" => outline::op_filter_identifiers(payload),
        "rm_read_code_source" => outline::op_read_code_source(payload),
        "rm_walk_files" => outline::op_walk_files(payload),
        "rm_list_files" => outline::op_list_files(payload),
        "rm_filter_scan_files" => outline::op_filter_scan_files(payload),
        "rm_pagerank_solve" => rank::op_pagerank_solve(payload),
        "rm_build_rank_graph" => rank::op_build_rank_graph(payload),
        "rm_sumbd_score" => rank::op_sumbd_score(payload),
        "rm_ensure_scores" => rank::op_ensure_scores(payload),
        "rm_fallback_scores" => rank::op_fallback_scores(payload),
        "rm_render_map" => render::op_render_map(payload),
        "rm_source_read_minimum" => stream_protocol::op_source_read_minimum(payload),
        "rm_validate_stream_limits" => stream_protocol::op_validate_stream_limits(payload),
        "rm_limits_from_launch_policy" => stream_protocol::op_limits_from_launch_policy(payload),
        "rm_build_discovery_fallback_plan" => {
            stream_protocol::op_build_discovery_fallback_plan(payload)
        }
        "rm_stream_prepare_selection" => stream_protocol::op_stream_prepare_selection(payload),
        "rm_stream_validate_row" => stream_protocol::op_stream_validate_row(payload),
        "rm_stream_classify_eof" => stream_protocol::op_stream_classify_eof(payload),
        "rm_stream_frame_length" => stream_protocol::op_stream_frame_length(payload),
        "rm_validate_owned_scope" => stream_protocol::op_validate_owned_scope(payload),
        "rm_validate_runtime_binding" => stream_protocol::op_validate_runtime_binding(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown repo_map op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use serde_json::json;

    #[test]
    fn op_names_all_prefixed_and_dispatched() {
        let mut state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("rm_"), "missing rm_ prefix: {op}");
        }
        let err = dispatch(&mut state, "rm_nonexistent", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn catalog_tables_strictly_sorted() {
        assert!(catalog::SKIP_EXTENSIONS.windows(2).all(|w| w[0] < w[1]));
        assert!(catalog::STOP_WORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(catalog::CATALOG_EXTENSIONS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn python_tags_preserve_ast_segments_unicode_and_crlf() {
        let source = concat!(
            "UNICODE = \"中文\"; OTHER = 2\r\n",
            "@decorate\r\n",
            "def example(\r\n    arg=\"中文\",\r\n):\r\n",
            "    class Nested:\r\n        def method(self): return arg\r\n",
        );
        let tags = python_tags::extract_python_tags(source);
        let pairs: Vec<(&str, &str, usize, usize)> = tags
            .iter()
            .map(|t| (t.name.as_str(), t.signature.as_str(), t.line, t.indent))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("UNICODE", "UNICODE = \"中文\"", 1, 0),
                ("OTHER", "OTHER = 2", 1, 0),
                ("example", "def example(", 3, 0),
                ("Nested", "class Nested:", 6, 1),
                ("method", "def method(self): return arg", 7, 2),
            ]
        );
    }

    #[test]
    fn python_tags_preorder_body_only_and_syntax_errors() {
        let source = concat!(
            "PUBLIC = 1\n",
            "_PRIVATE = 2\n",
            "class Outer:\n",
            "    VALUE = 3\n",
            "    async def method(self):\n",
            "        def _tmp_nested(): return 1\n",
            "if True:\n",
            "    def conditional(): return 2\n",
            "def last(): return 3\n",
        );
        let tags = python_tags::extract_python_tags(source);
        let summary: Vec<(&str, &str, usize)> = tags
            .iter()
            .map(|t| (t.name.as_str(), t.kind, t.indent))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("PUBLIC", "var", 0),
                ("Outer", "class", 0),
                ("method", "def", 1),
                ("_tmp_nested", "def", 2),
                ("last", "def", 0),
            ]
        );
        assert!(python_tags::extract_python_tags("def broken(:\n").is_empty());
        assert!(python_tags::extract_python_tags("\u{FEFF}def bom(): pass\n").is_empty());
    }

    #[test]
    fn test_path_and_generated_detection() {
        let cases = [
            ("tests/test_foo.py", true),
            ("test/foo.py", true),
            ("lib/tests/util.py", true),
            ("conftest.py", true),
            ("foo_test.py", true),
            ("test_bar.py", true),
            ("x.test.ts", true),
            ("x.spec.ts", true),
            ("lib/storage/lock.py", false),
            ("lib/testing_helpers.py", false),
            ("contest.py", false),
            ("tests.py", false),
        ];
        for (path, expected) in cases {
            assert_eq!(
                catalog::is_test_path(&wire::PyStr::from_str_plain(path)),
                expected,
                "path={path}"
            );
        }
        assert!(catalog::is_generated(&wire::PyStr::from_str_plain(
            "app.generated.js"
        )));
        assert!(!catalog::is_generated(&wire::PyStr::from_str_plain(
            "src/main.py"
        )));
    }

    #[test]
    fn pagerank_convergence_and_nonconvergence() {
        let scores = rank::pagerank_solve(
            &[0, 1, 2, 2],
            &[1, 2],
            &[1.0, 1.0],
            &[1.0, 1.0, 1.0],
            1e-6,
            100,
        )
        .expect("converges");
        assert_eq!(scores.len(), 3);
        let sum: f64 = scores.iter().sum();
        assert!((sum - 1.0).abs() < 1e-6);

        let err = rank::pagerank_solve(
            &[0, 1, 2, 2],
            &[1, 2],
            &[1.0, 1.0],
            &[1.0, 1.0, 1.0],
            1e-6,
            1,
        )
        .unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");
        assert!(err.message.contains("converge"));
    }

    #[test]
    fn sumbd_orders_referenced_file_first_and_penalizes_tests() {
        let mut state = RpcState::new();
        let res = dispatch(
            &mut state,
            "rm_sumbd_score",
            &json!({
                "definitions": {
                    "Engine": ["a.py", "b.py"],
                    "Helper": ["b.py", "c.py"],
                    "Leaf": ["tests/test_leaf.py"],
                },
                "references": {
                    "Engine": ["b.py", "c.py", "d.py"],
                    "Helper": ["a.py", "d.py"],
                    "Leaf": ["a.py", "c.py"],
                },
                "chat_rel_paths": ["a.py"],
            }),
        )
        .expect("sumbd score");
        let obj = res.as_object().expect("object");
        assert!(obj["a.py"].as_f64().unwrap() > obj["tests/test_leaf.py"].as_f64().unwrap());
    }

    #[test]
    fn render_escapes_surrogates_and_control_chars_reversibly() {
        let mut state = RpcState::new();
        let bad_wire = wire::PyStr::from_os_bytes(b"invalid-\xff.py").to_wire();
        let mut file_scores = serde_json::Map::new();
        file_scores.insert(bad_wire.clone(), json!(1.0));
        file_scores.insert("src/普通.py".to_string(), json!(2.0));
        let mut tags_by_file = serde_json::Map::new();
        tags_by_file.insert(
            bad_wire,
            json!([{"name": "symbol", "line": 1, "kind": "def", "signature": "def symbol(): pass", "indent": 0}]),
        );
        tags_by_file.insert(
            "src/普通.py".to_string(),
            json!([{"name": "ok", "line": 1, "kind": "def", "signature": "def ok(): pass", "indent": 0}]),
        );
        let res = dispatch(
            &mut state,
            "rm_render_map",
            &json!({
                "file_scores": file_scores,
                "tags_by_file": tags_by_file,
                "chat_rel_paths": [],
            }),
        )
        .expect("render");
        let text = res["text"].as_str().unwrap();
        assert!(text.contains("src/普通.py:\n  1: def ok(): pass"));
        assert!(text.contains("\"invalid-\\udcff.py\":\n  1: def symbol(): pass"));
        assert_eq!(res["stats"]["files_shown"], 2);
        assert_eq!(res["stats"]["tags_shown"], 2);
        assert_eq!(
            res["stats"]["est_tokens"].as_u64().unwrap() as usize,
            text.chars().count().div_ceil(3)
        );
    }

    #[test]
    fn stream_selection_and_row_validation() {
        let mut state = RpcState::new();
        let raw = b"\x00a.py\x00tests/t.py\x00";
        let sel = dispatch(
            &mut state,
            "rm_stream_prepare_selection",
            &json!({
                "raw_b64": BASE64.encode(raw),
                "path": "",
                "focus": "",
                "include_refs": true,
                "include_tests": false,
                "max_source_bytes": 524288,
                "max_ref_bytes": 65536,
                "request_bytes": 1_048_576,
            }),
        )
        .expect("selection");
        assert_eq!(sel["files"], json!(["a.py", "tests/t.py"]));
        assert_eq!(sel["selected"], json!([["a.py", 0]]));

        let row_bytes = serde_json::to_vec(&json!({
            "path_index": 0,
            "text": "def a(): pass\n",
            "admitted": true,
            "tags": [],
            "grammar_error": null,
        }))
        .unwrap();
        let validated = dispatch(
            &mut state,
            "rm_stream_validate_row",
            &json!({
                "raw_b64": BASE64.encode(row_bytes),
                "expected_index": 0,
                "name": "a.py",
                "strict": true,
            }),
        )
        .expect("valid row");
        assert_eq!(validated["is_py"], json!(true));
        assert_eq!(validated["skip"], json!(false));

        let bad_row = serde_json::to_vec(&json!({
            "path_index": false,
            "text": "def a(): pass\n",
            "admitted": true,
            "tags": [],
            "grammar_error": null,
        }))
        .unwrap();
        let err = dispatch(
            &mut state,
            "rm_stream_validate_row",
            &json!({
                "raw_b64": BASE64.encode(bad_row),
                "expected_index": 0,
                "name": "a.py",
                "strict": true,
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn stream_limits_validation_and_launch_policy() {
        let mut state = RpcState::new();
        let min = dispatch(
            &mut state,
            "rm_source_read_minimum",
            &json!({"max_source_bytes": 524288, "max_ref_bytes": 65536}),
        )
        .unwrap();
        assert_eq!(min, json!(524288));

        let from_policy = dispatch(
            &mut state,
            "rm_limits_from_launch_policy",
            &json!({
                "is_mapping": true,
                "capacity": 1_048_576,
                "sys_maxsize": i64::MAX,
                "max_source_bytes": 524288,
                "max_ref_bytes": 65536,
            }),
        )
        .unwrap();
        assert_eq!(
            from_policy,
            json!([1_048_576, 1_048_576, 1_048_576, 524288])
        );

        let bad_bool = dispatch(
            &mut state,
            "rm_limits_from_launch_policy",
            &json!({
                "is_mapping": true,
                "capacity": true,
                "sys_maxsize": i64::MAX,
            }),
        )
        .unwrap_err();
        assert_eq!(bad_bool.error_type, "ValueError");

        let eof = dispatch(
            &mut state,
            "rm_stream_classify_eof",
            &json!({"returncode": -15, "expired": false, "cancelled": false, "stage": "source"}),
        )
        .unwrap();
        assert_eq!(
            eof,
            json!({"kind": "failure", "status": -15, "stage": "source"})
        );

        let bind_err = dispatch(
            &mut state,
            "rm_validate_runtime_binding",
            &json!({"session_matches": false, "closed": false, "has_previous": false, "previous_matches": false}),
        )
        .unwrap_err();
        assert_eq!(bind_err.error_type, "PermissionError");

        let fb = dispatch(
            &mut state,
            "rm_stream_frame_length",
            &json!({"header_b64": BASE64.encode(u64::MAX.to_le_bytes()), "limit": 1024, "allow_fallback": true}),
        )
        .unwrap();
        assert_eq!(fb, Value::Null);
        let ok_len = dispatch(
            &mut state,
            "rm_stream_frame_length",
            &json!({"header_b64": BASE64.encode(42u64.to_le_bytes()), "limit": 1024, "allow_fallback": false}),
        )
        .unwrap();
        assert_eq!(ok_len, json!(42));
        let over = dispatch(
            &mut state,
            "rm_stream_frame_length",
            &json!({"header_b64": BASE64.encode(2048u64.to_le_bytes()), "limit": 1024, "allow_fallback": false}),
        )
        .unwrap_err();
        assert_eq!(over.error_type, "ValueError");
    }
}
