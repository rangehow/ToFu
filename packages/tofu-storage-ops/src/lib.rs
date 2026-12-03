#![forbid(unsafe_code)]
//! Pure-Rust storage operations engine (`tofu-storage-ops`) for Tofu Phase 5.
//!
//! Covers storage codecs, offline Tofu-DB migration planning/transforms/verifiers,
//! Turn projection paging, filesystem capability probes & policy, storage boundary
//! diagnostics, plugin manifests, connection files, projection paths, MCP wire
//! declarations, model continuation witnesses, preflight, fastpath governance,
//! and supervisor/runtime control helpers.

pub mod codecs;
pub mod migration;
pub mod rpc;
pub mod storage;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use serde_json::{json, Value};

    use crate::rpc::{dispatch_op, RpcState};

    fn call(state: &mut RpcState, op: &str, payload: Value) -> Value {
        dispatch_op(state, op, &payload).unwrap_or_else(|e| {
            panic!(
                "op={op} failed unexpectedly: {} ({})",
                e.message, e.error_type
            )
        })
    }

    #[test]
    fn ping_version_and_unknown_op() {
        let mut st = RpcState::new();
        let ping = call(&mut st, "ping", json!({}));
        assert_eq!(ping["pong"], true);
        assert_eq!(ping["crate"], "tofu-storage-ops");

        let ver = call(&mut st, "version", json!({}));
        assert_eq!(ver["unsafe_code"], "forbid");
        assert_eq!(ver["libpython"], false);

        let err = dispatch_op(&mut st, "nonexistent.op", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn codecs_roundtrip_projection_and_receipt() {
        let mut st = RpcState::new();
        let proj = json!({
            "segments": [
                {"type": "tool", "toolCallId": "tc1", "input": {"k": "v"}, "result": {"content": "hello"}}
            ],
            "toolRounds": [
                {"toolCallId": "tc1", "toolArgs": {"k": "v"}, "toolContent": "hello"}
            ]
        });
        let enc = call(
            &mut st,
            "codecs.projection.encode",
            json!({"projection": proj}),
        );
        assert!(enc.get("_tofuStorageProjectionCodec").is_some());
        let dec = call(
            &mut st,
            "codecs.projection.decode",
            json!({"projection": enc}),
        );
        assert_eq!(dec, proj);

        let key = call(
            &mut st,
            "codecs.receipt.key_v2",
            json!({"command_id": "cmd-1"}),
        );
        assert_eq!(key["key_hex"].as_str().unwrap().len(), 64);

        let r_enc = call(
            &mut st,
            "codecs.receipt.encode",
            json!({"response": {"ok": true, "n": 42}, "threshold_bytes": 1024}),
        );
        let r_dec = call(
            &mut st,
            "codecs.receipt.decode",
            json!({"bytes_b64": r_enc["bytes_b64"], "threshold_bytes": 1024}),
        );
        assert_eq!(r_dec, json!({"ok": true, "n": 42}));
    }

    #[test]
    fn migration_source_sql_and_catalog_validation() {
        let mut st = RpcState::new();
        let ident = call(
            &mut st,
            "migration.source.quote_ident",
            json!({"value": "a\"b"}),
        );
        assert_eq!(ident, json!("\"a\"\"b\""));

        let err = dispatch_op(
            &mut st,
            "migration.source.check_query_plan",
            &json!({"details": ["USE TEMP B-TREE FOR ORDER BY"], "require_search": false}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "MigrationSourceError");

        let rows_sql = call(
            &mut st,
            "migration.source.build_rows_sql",
            json!({
                "table": "storage_records",
                "declared": ["namespace", "record_key", "value_json"],
                "primary": ["namespace", "record_key"],
                "key_columns": ["namespace", "record_key"],
                "columns": ["namespace", "record_key", "value_json"],
                "max_key_columns": 8,
                "max_batch_rows": 128,
                "batch_rows": 16,
                "max_row_bytes": 1048576,
                "has_after": false,
                "has_prefix": false,
            }),
        );
        assert!(rows_sql["initial_sql"]
            .as_str()
            .unwrap()
            .contains("ORDER BY \"namespace\",\"record_key\" LIMIT ?"));

        let page = call(
            &mut st,
            "migration.import.validate_record_catalog_page",
            json!({
                "page": {
                    "records": [{"namespace": "prefs", "key": "a"}],
                    "cursor": null
                },
                "max_rows": 128,
                "label": "migration record",
                "cursor": null,
                "previous_hex": ""
            }),
        );
        assert_eq!(page["records"].as_array().unwrap().len(), 1);

        let verdict = call(
            &mut st,
            "migration.import.certify_rollback_verdict",
            json!({
                "domains": ["tenant_users", "conversations", "records"],
                "entries": {
                    "tenant_users": {"complete": true},
                    "conversations": {"complete": false}
                }
            }),
        );
        assert_eq!(verdict["rollbackSafe"], true);
        assert_eq!(verdict["completeDomains"], json!(["tenant_users"]));
        assert_eq!(verdict["incompleteDomains"], json!(["conversations"]));
        assert_eq!(verdict["unchangedDomains"], json!(["records"]));
    }

    #[test]
    fn migration_transcript_stream_and_pager() {
        use base64::Engine;
        let mut st = RpcState::new();
        let sh = call(
            &mut st,
            "migration.transcript.stream.open",
            json!({"max_source_bytes": 1048576, "decode_codec": false}),
        )["handle"]
            .as_u64()
            .unwrap();
        let chunk_b64 = base64::engine::general_purpose::STANDARD
            .encode(b"[{\"role\":\"user\",\"content\":\"hi\"}]");
        let r1 = call(
            &mut st,
            "migration.transcript.stream.feed",
            json!({"handle": sh, "chunk_b64": chunk_b64}),
        );
        assert_eq!(r1.as_array().unwrap().len(), 1);
        let fin = call(
            &mut st,
            "migration.transcript.stream.finish",
            json!({"handle": sh}),
        );
        assert_eq!(fin["ok"], true);
    }

    #[test]
    fn storage_projection_paths_dangling_symlink_and_boundary_and_fastpath() {
        let mut st = RpcState::new();
        let tmp = tempfile::tempdir().unwrap();
        let auth = tmp.path().join("tofudb-authority");
        fs::create_dir_all(&auth).unwrap();
        let link = tmp.path().join("dangling-link");
        symlink(auth.join("inside-auth"), &link).unwrap();
        let err = dispatch_op(
            &mut st,
            "storage.projection_paths.validate_dir",
            &json!({"directory": link.to_string_lossy(), "authority": auth.to_string_lossy()}),
        )
        .unwrap_err();
        assert!(err.message.contains("overlap"));

        let recv = call(
            &mut st,
            "storage.boundary.check_database_receiver",
            json!({"identifiers": ["my_db"]}),
        );
        assert_eq!(recv, json!(true));

        let pre = call(
            &mut st,
            "storage.fastpath.plan_launch_pre",
            json!({"mode": "off", "authority": "/tmp/a", "has_fastpath_marker": false}),
        );
        assert_eq!(pre["decided"], true);
        assert_eq!(pre["reason"], "disabled");

        let q = call(
            &mut st,
            "storage.event_batcher.quantiles",
            json!({"samples": [10.0, 20.0, 30.0, 40.0, 50.0]}),
        );
        assert_eq!(q["persist_lag_samples"], json!(5));
        assert_eq!(q["persist_lag_max_ms"], json!(50.0));
    }

    #[test]
    fn supervisor_lifecycle_and_migration_runner_dispatch() {
        let mut st = RpcState::new();
        let deadline = call(
            &mut st,
            "storage.supervisor.startup_deadline",
            json!({"action": "init", "started_at": 1.0, "stall_timeout": 2.0, "hard_timeout": 10.0}),
        );
        assert_eq!(deadline["stall_deadline"], json!(3.0));

        let streak = call(
            &mut st,
            "storage.supervisor.liveness_streak",
            json!({"action": "init", "threshold": 3, "budget_seconds": 120.0}),
        );
        assert_eq!(streak["state"]["failures"], json!(0));

        let resolved = call(
            &mut st,
            "storage.supervisor.resolve_transport",
            json!({"transport": "auto", "volume_class": "local", "embedded_library": true}),
        );
        assert_eq!(resolved["transport"], json!("embedded"));

        let plan = call(
            &mut st,
            "migration.runner.plan",
            json!({"kind": "prefix", "progress": null}),
        );
        assert_eq!(plan["mode"], json!("fresh"));
    }

    #[test]
    fn supervisor_ops_kernel_wait_and_liveness_and_manifest() {
        let mut st = RpcState::new();
        let wait = call(
            &mut st,
            "storage.supervisor.engine_kernel_wait",
            json!({
                "arch": "x86_64",
                "threads": [
                    {"tid": "1234", "stat": "1234 (tofu-db) S 1 1", "syscall": "74 0x3 0 0 0 0 0 0 0", "fd_targets": {"3": "/data/wal"}}
                ]
            }),
        );
        assert!(wait.as_str().unwrap().contains("fsync()"));

        let cfg = call(
            &mut st,
            "storage.supervisor.liveness_config",
            json!({"interval": "", "deadline": "", "unresponsive": "", "threshold": ""}),
        );
        assert!(cfg["unresponsive"].as_f64().unwrap() > 0.0);

        let mf = call(
            &mut st,
            "storage.manifest.validate",
            json!({
                "value": {
                    "namespace": "plugin.test",
                    "version": 1,
                    "tables": [
                        {
                            "name": "items",
                            "primary_key": ["id"],
                            "columns": [{"name": "id", "type": "string", "required": true}]
                        }
                    ],
                    "operations": [
                        {"name": "get_item", "table": "items", "action": "get"}
                    ]
                }
            }),
        );
        assert_eq!(mf["namespace"], json!("plugin.test"));
        assert_eq!(mf["tables"][0]["name"], json!("items"));
    }
}
