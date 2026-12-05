//! Standalone pure-Rust engine for ToFu MCP domain, provider profiles/probing/catalogs,
//! tool-input repair, model info, tool results, and token counting.
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps (Design Principle 3).

#![forbid(unsafe_code)]

pub mod error;
pub mod mcp;
pub mod model_info;
pub mod provider;
pub mod rpc;
pub mod token_counter;
pub mod tool_input_repair;
pub mod tool_results;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use crate::rpc::{dispatch_op, RpcState};

    fn call(state: &mut RpcState, op: &str, payload: Value) -> Value {
        dispatch_op(state, op, &payload).unwrap_or_else(|e| panic!("op {op} failed: {e:?}"))
    }

    #[test]
    fn rpc_meta_ops_and_unknown_error() {
        let mut state = RpcState::new();
        let ver = call(&mut state, "version", json!({}));
        assert_eq!(ver["crate"], json!("tofu-mcp-and-tooling"));
        assert_eq!(ver["version"], json!(crate::VERSION));
        assert_eq!(ver["protocol_version"], json!(crate::PROTOCOL_VERSION));

        let ping = call(&mut state, "ping", json!({}));
        assert_eq!(ping["pong"], json!(true));
        assert!(ping["pid"].as_u64().unwrap_or(0) > 0);

        let ops = call(&mut state, "ops", json!({}));
        let arr = ops.as_array().expect("ops array");
        assert!(arr.len() >= 180, "expected >=180 ops, got {}", arr.len());
        assert!(arr.iter().any(|v| v == "mi_family_probe"));
        assert!(arr.iter().any(|v| v == "tir_try_parse_json"));
        assert!(arr.iter().any(|v| v == "tr_cred_build"));
        assert!(arr.iter().any(|v| v == "tc_cheap_estimate_text"));
        assert!(arr.iter().any(|v| v == "prov_sanitise_extra_headers"));
        assert!(arr.iter().any(|v| v == "mcp_builtin_catalog"));

        assert!(dispatch_op(&mut state, "nonexistent_op", &json!({})).is_err());
    }

    #[test]
    fn domain_model_info_core_ops() {
        let mut state = RpcState::new();
        assert_eq!(
            call(
                &mut state,
                "mi_family_probe",
                json!({"kind": "claude", "model": "claude-sonnet-4-5"}),
            ),
            json!(true)
        );
        assert_eq!(
            call(
                &mut state,
                "mi_family_probe",
                json!({"kind": "gemini", "model": "claude-sonnet-4-5"}),
            ),
            json!(false)
        );

        let ctx = call(
            &mut state,
            "mi_static_context_profile",
            json!({"model": "gpt-5.4"}),
        );
        assert!(ctx["window"].as_u64().unwrap_or(0) > 0);

        let kind = call(&mut state, "mi_model_kind", json!({"caps": ["embedding"]}));
        assert_eq!(kind, json!("embedding"));
    }

    #[test]
    fn domain_tool_input_repair_core_ops() {
        let mut state = RpcState::new();
        let parsed = call(
            &mut state,
            "tir_try_parse_json",
            json!({"s": "{\"a\": 1, \"b\": [2, 3]}"}),
        );
        assert_eq!(parsed, json!([true, {"a": 1, "b": [2, 3]}]));

        let coerced = call(
            &mut state,
            "tir_coerce_primitive",
            json!({"value": "42", "target": "integer"}),
        );
        assert_eq!(coerced, json!([true, 42]));

        let stripped = call(
            &mut state,
            "tir_strip_leaked_tool_call_syntax",
            json!({"value": "hello</antml:parameter>"}),
        );
        assert_eq!(stripped, json!([true, "hello"]));
    }

    #[test]
    fn domain_tool_results_core_ops() {
        let mut state = RpcState::new();
        let built = call(
            &mut state,
            "tr_cred_build",
            json!({"labelled_values": [["api_key", "sk-secret1234567890abcdef"]]}),
        );
        let handle = built["id"].as_u64().expect("redactor handle");
        let redacted = call(
            &mut state,
            "tr_cred_redact",
            json!({"id": handle, "text": "token=sk-secret1234567890abcdef"}),
        );
        let text = redacted.as_str().unwrap_or("");
        assert!(!text.contains("sk-secret1234567890abcdef"));

        let ids = call(
            &mut state,
            "tr_ensure_unique_call_ids",
            json!({"tool_calls": [{"id": "dup"}, {"id": "dup"}], "claimed_ids": [], "id_prefix": "call"}),
        );
        assert_eq!(ids["repaired"], json!(1));
        assert_eq!(ids["updates"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn domain_token_counter_core_ops() {
        let mut state = RpcState::new();
        let est = call(
            &mut state,
            "tc_cheap_estimate_text",
            json!({"text": "Hello world from pure Rust token counter!"}),
        );
        assert!(est.as_u64().unwrap_or(0) >= 5);

        let enc = call(
            &mut state,
            "tc_encoding_for_model",
            json!({"model": "gpt-4o"}),
        );
        assert_eq!(enc, json!("o200k_base"));
    }

    #[test]
    fn domain_provider_core_ops() {
        let mut state = RpcState::new();
        let san = call(
            &mut state,
            "prov_sanitise_extra_headers",
            json!({"raw": {"X-Custom-Header": "ok-value"}}),
        );
        assert_eq!(san["clean"]["X-Custom-Header"], json!("ok-value"));
        assert!(san["error"].is_null());

        assert_eq!(
            call(
                &mut state,
                "prov_is_credential_header",
                json!({"name": "Authorization"}),
            ),
            json!(true)
        );
        assert_eq!(
            call(
                &mut state,
                "prov_is_credential_header",
                json!({"name": "X-Request-Id"}),
            ),
            json!(false)
        );
    }

    #[test]
    fn domain_mcp_core_ops() {
        let mut state = RpcState::new();

        // Namespacing & transport redaction
        let ns = call(
            &mut state,
            "mcp_make_namespaced_name",
            json!({"server_name": "overleaf", "tool_name": "list_projects"}),
        );
        assert_eq!(ns, json!("mcp__overleaf__list_projects"));
        let parsed = call(
            &mut state,
            "mcp_parse_namespaced_name",
            json!({"namespaced": ns}),
        );
        assert_eq!(parsed, json!(["overleaf", "list_projects"]));

        let red_url = call(
            &mut state,
            "mcp_redact_url",
            json!({"url": "https://mcp.example.com/sse?api_key=supersecret&v=1"}),
        );
        let red_s = red_url.as_str().unwrap_or("");
        assert!(!red_s.contains("supersecret"));
        assert!(red_s.contains("mcp.example.com"));

        // Builtin catalog & stale Overleaf migration
        let cat = call(
            &mut state,
            "mcp_builtin_catalog",
            json!({"github_batch_path": "/tmp/gh-batch"}),
        );
        assert!(cat.as_array().is_some_and(|a| a.len() >= 45));
        let overleaf = cat
            .as_array()
            .unwrap()
            .iter()
            .find(|server| server["id"] == "overleaf")
            .unwrap();
        assert_eq!(overleaf["command"], json!("uvx"));
        assert_eq!(
            overleaf["args"],
            json!([
                "--exclude-newer-package",
                "overleaf-mcp-plus=false",
                "--from",
                "overleaf-mcp-plus[compile]==0.3.2",
                "overleaf-mcp"
            ])
        );
        let batch = cat
            .as_array()
            .unwrap()
            .iter()
            .find(|server| server["id"] == "github-batch")
            .unwrap();
        assert_eq!(batch["args"][1], json!("/tmp/gh-batch"));
        let without_path = call(&mut state, "mcp_builtin_catalog", json!({}));
        assert!(without_path
            .as_array()
            .unwrap()
            .iter()
            .all(|server| server["id"] != "github-batch"));

        let mig = call(
            &mut state,
            "mcp_migrate_stale_entries",
            json!({
                "config": {
                    "overleaf": {
                        "command": "uvx",
                        "args": ["--from", "overleaf-mcp-plus[compile]==0.3.1", "overleaf-mcp"]
                    }
                }
            }),
        );
        assert_eq!(mig["changed"], json!(true));
        assert_eq!(mig["config"]["overleaf"]["command"], json!("uvx"));
        assert_eq!(
            mig["config"]["overleaf"]["args"],
            json!([
                "--exclude-newer-package",
                "overleaf-mcp-plus=false",
                "--from",
                "overleaf-mcp-plus[compile]==0.3.2",
                "overleaf-mcp"
            ])
        );
        let repaired = call(
            &mut state,
            "mcp_migrate_stale_entries",
            json!({
                "config": {
                    "overleaf": {"command": "tofu-overleaf-mcp", "args": []}
                }
            }),
        );
        assert_eq!(repaired["changed"], json!(true));
        assert_eq!(repaired["config"]["overleaf"], mig["config"]["overleaf"]);
        let again = call(
            &mut state,
            "mcp_migrate_stale_entries",
            json!({"config": mig["config"]}),
        );
        assert_eq!(again["changed"], json!(false));

        // Version comparison (including Unicode digits & arbitrary-precision integers)
        assert_eq!(
            call(
                &mut state,
                "mcp_compare_versions",
                json!({"a": "99999999999999999999999.1", "b": "99999999999999999999998.9"})
            ),
            json!(1)
        );
        assert_eq!(
            call(
                &mut state,
                "mcp_compare_versions",
                json!({"a": "1.0.0rc1", "b": "1.0.0"})
            ),
            json!(-1)
        );
        assert_eq!(
            call(
                &mut state,
                "mcp_parse_version_valid",
                json!({"value": "\u{0663}.\u{0660}"})
            ),
            json!([["3", "0"], [0, "0"]])
        );

        // RFC 2104 HMAC-SHA-256 test vector (RFC 4231 Case 2)
        let mac = crate::mcp::updates_and_credentials::hmac_sha256_hex(
            b"Jefe",
            b"what do ya want for nothing?",
        );
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        // Owner-scoped display name LRU cache
        let pid = "6a1e782e9ba0ae3d7727a668";
        call(
            &mut state,
            "mcp_names_set_project_name",
            json!({"owner": 1, "project_id": pid, "name": "Owner A Thesis", "capacity": 16}),
        );
        assert_eq!(
            call(
                &mut state,
                "mcp_names_get_project_name",
                json!({"owner": 1, "project_id": pid})
            ),
            json!("Owner A Thesis")
        );
        assert_eq!(
            call(
                &mut state,
                "mcp_names_get_project_name",
                json!({"owner": 2, "project_id": pid})
            ),
            json!("")
        );

        // Vendor egress identity matches Python urllib.parse.urlsplit
        assert_eq!(
            call(
                &mut state,
                "mcp_vendor_egress_identity",
                json!({"url": "http://alice:secret@gw.internal:8080"})
            ),
            json!("http://gw.internal:8080:alice")
        );
        assert_eq!(
            call(
                &mut state,
                "mcp_vendor_egress_identity",
                json!({"url": "http://[::1]:8080"})
            ),
            json!("http://::1:8080:")
        );
        assert_eq!(
            call(
                &mut state,
                "mcp_vendor_egress_identity",
                json!({"url": "localhost"})
            ),
            json!("://::")
        );
    }

    #[test]
    fn builtin_catalogs_have_no_host_local_launch_paths() {
        const FRONT: &str =
            include_str!("../../../packages/tofu-front-rs/host/src/routes/mcp_catalog.json");
        const EMBEDDED: &str = include_str!("mcp/catalog_data.json");
        for (label, text) in [("front", FRONT), ("embedded", EMBEDDED)] {
            let doc: Value = serde_json::from_str(text).unwrap();
            let servers = doc
                .get("catalog")
                .and_then(Value::as_array)
                .or_else(|| doc.as_array())
                .unwrap();
            for server in servers {
                let id = server["id"].as_str().unwrap_or("");
                let command = server["command"].as_str().unwrap_or("");
                assert!(!command.starts_with('/'), "{label} {id}: {command}");
                for arg in server["args"].as_array().into_iter().flatten() {
                    let arg = arg.as_str().unwrap_or("");
                    assert!(
                        !(arg.starts_with("/mnt/")
                            || arg.starts_with("/home/")
                            || arg.contains("/.tofu/")),
                        "{label} {id}: host-local launch path {arg}"
                    );
                }
            }
        }
    }
}
