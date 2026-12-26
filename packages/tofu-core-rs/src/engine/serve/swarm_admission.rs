//! Exact-lifecycle Swarm session slot allocation, admission, and archive projection.
//!
//! Ensures resident `spawn_agents` waves always admit through `save_mode: "launch"`
//! so canonical `swarm:{owner}:{conv_id}` slots remain reusable after
//! `swarm.session.delete_exact` marks them lifecycle-managed (`key_has_lifecycle = true`)
//! on both TofuDB and SQL authority, while deterministically isolating concurrent
//! waves onto sibling keys `swarm:{owner}:{conv_id}:{run_tag}`.

use serde_json::{json, Value};
use tofu_bytes_util::normalize_project_path;
use tofu_storage_client::{swarm_archive, StorageError, StorageV2Client};

use super::bounded_swarm_command_id;
use crate::engine::resident::SwarmSessionRegistry;

/// Canonical `RUN_RESULT_FIELDS` projected by `tofu-db::swarm::lifecycle` and
/// `tofu-sql-authority::swarm_teardown::verify_archives`.
pub(super) const CANONICAL_SWARM_RUN_RESULT_FIELDS: &[&str] = &[
    "status",
    "final_answer",
    "error_message",
    "contract_error",
    "recovery_reason",
    "elapsed_seconds",
    "rounds_used",
    "tool_calls_made",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "cost_usd",
];

pub(super) fn project_canonical_archive_result(result: &Value, rounds_used: u64) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = result.as_object() {
        for field in CANONICAL_SWARM_RUN_RESULT_FIELDS {
            if let Some(val) = obj.get(*field) {
                out.insert((*field).to_owned(), val.clone());
            }
        }
    }
    if rounds_used != 0 || out.contains_key("rounds_used") {
        out.insert("rounds_used".to_owned(), json!(rounds_used));
    }
    Value::Object(out)
}

/// Build the exact-run identity required by `swarm.session.delete_exact`
/// (mirroring `tofu-db::swarm::lifecycle::session_identity` and
/// `tofu-sql-authority::swarm_teardown::delete_exact`).
pub(super) fn build_exact_teardown_identity(
    canonical: &str,
    owner_user_id: u64,
    existing: &Value,
) -> Option<serde_json::Map<String, Value>> {
    let run_id = existing["task_id"].as_str().filter(|s| !s.is_empty())?;
    let conv_id = existing["conv_id"].as_str()?;
    let config = existing["config"].as_object()?;
    let owner = config
        .get("user_id")
        .and_then(Value::as_u64)
        .filter(|&id| id == owner_user_id)?;
    let parent = config.get("parent_cfg").and_then(Value::as_object);
    let project = parent
        .and_then(|p| {
            p.get("canonicalProjectPath")
                .or_else(|| p.get("projectPath"))
                .and_then(Value::as_str)
        })
        .or_else(|| config.get("project_path").and_then(Value::as_str))
        .unwrap_or("");
    let tenant = parent
        .and_then(|p| p.get("_tenant_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut map = serde_json::Map::new();
    map.insert("swarm_key".into(), json!(canonical));
    map.insert("run_id".into(), json!(run_id));
    map.insert("owner_id".into(), json!(owner));
    map.insert("tenant_id".into(), json!(tenant));
    map.insert("conversation_id".into(), json!(conv_id));
    map.insert(
        "project_path".into(),
        json!(normalize_project_path(project)),
    );
    Some(map)
}

/// Verify locally that every agent in `existing` has a matching canonical
/// `swarm.run_results.v1` archive so `swarm.session.delete_exact` never trips a
/// predictable `database_conflict` on sessions that intentionally retained
/// unlanded worktree metadata in their archive record.
pub(super) fn terminated_session_archives_ready_for_exact_delete(
    client: &StorageV2Client,
    owner_user_id: u64,
    existing: &Value,
    identity: &serde_json::Map<String, Value>,
) -> bool {
    let Ok(owner_i64) = i64::try_from(owner_user_id) else {
        return false;
    };
    let Some(run_id) = identity.get("run_id").and_then(Value::as_str) else {
        return false;
    };
    let Some(agents) = existing.get("agents").and_then(Value::as_array) else {
        return false;
    };
    for agent in agents {
        let Some(agent_id) = agent.get("agent_id").and_then(Value::as_str) else {
            return false;
        };
        let rounds = agent
            .get("rounds_used")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let key = swarm_archive::key(owner_i64, run_id, agent_id);
        let Ok(row) = client.query(
            "record.get",
            json!({
                "namespace": swarm_archive::NAMESPACE,
                "key": key,
                "user_id": owner_i64,
            })
            .as_object(),
            None,
            None,
        ) else {
            return false;
        };
        let value = &row["value"];
        if row.is_null() || !value.is_object() {
            return false;
        }
        let mut expected_result = project_canonical_archive_result(&agent["result"], rounds);
        expected_result.sort_all_objects();
        let mut actual_result = value["result"].clone();
        actual_result.sort_all_objects();
        if value.get("format") != Some(&json!(swarm_archive::FORMAT))
            || value.get("agentId") != Some(&json!(agent_id))
            || value.get("ownerId") != Some(&json!(owner_user_id))
            || value.get("swarmRunId") != Some(&json!(run_id))
            || value.get("swarmKey") != identity.get("swarm_key")
            || value.get("conversationId") != identity.get("conversation_id")
            || value.get("role") != agent.get("role")
            || value.get("objective") != agent.get("objective")
            || value.get("status") != agent.get("status")
            || actual_result != expected_result
        {
            return false;
        }
    }
    true
}

pub(super) fn admitted_swarm_keys(
    owner_user_id: u64,
    conversation_id: &str,
    attempt_id: &str,
    run_digest: &str,
) -> (String, String) {
    let scope = if conversation_id.is_empty() {
        attempt_id
    } else {
        conversation_id
    };
    let canonical = format!("swarm:{owner_user_id}:{scope}");
    let sibling = format!("{canonical}:{}", &run_digest[..12]);
    (canonical, sibling)
}

pub(super) fn format_storage_error_detail(err: &StorageError) -> String {
    let msg = err.message.trim();
    if msg.is_empty() || msg == err.code {
        err.code.clone()
    } else {
        format!("{}: {}", err.code, msg)
    }
}

/// Allocate the durable `swarm_key` for an admitted Swarm run:
/// - Prefer the canonical `swarm:{owner}:{conv_id}` slot so default `poll` and
///   UI reads resolve immediately. If a prior run in that slot is already
///   `terminated` (and inactive locally), retire its session header via exact
///   `swarm.session.delete_exact` (its per-agent records remain durable in
///   `swarm.run_results.v1`).
/// - If another Swarm run is actively executing concurrently on the canonical
///   slot (or a prior terminated run still holds unlanded worktree metadata),
///   allocate an isolated sibling key `swarm:{owner}:{conv_id}:{run_tag}` so
///   both Swarm waves execute cleanly without `database_conflict`.
pub(super) fn allocate_admitted_swarm_key(
    client: &StorageV2Client,
    swarms: &SwarmSessionRegistry,
    owner_user_id: u64,
    conversation_id: &str,
    attempt_id: &str,
    run_digest: &str,
    cmd_prefix: &str,
) -> String {
    let (canonical, sibling) =
        admitted_swarm_keys(owner_user_id, conversation_id, attempt_id, run_digest);
    if swarms.is_swarm_active(owner_user_id, &canonical) {
        return sibling;
    }
    let existing = client
        .query(
            "swarm.session.get",
            json!({
                "swarm_key": canonical,
                "user_id": owner_user_id,
                "include_agents": true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap_or(Value::Null);
    if existing.is_null() {
        return canonical;
    }
    if existing["status"].as_str() == Some("terminated") {
        if let Some(identity) = build_exact_teardown_identity(&canonical, owner_user_id, &existing)
        {
            if terminated_session_archives_ready_for_exact_delete(
                client,
                owner_user_id,
                &existing,
                &identity,
            ) {
                let prev_run_id = identity["run_id"].as_str().unwrap_or("");
                let lifecycle = client
                    .query("swarm.session.lifecycle.get", Some(&identity), None, None)
                    .unwrap_or(Value::Null);
                let writer_epoch = lifecycle
                    .get("checkpoint_writer_epoch")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let mut delete_payload = identity.clone();
                delete_payload.insert("disposition".into(), json!("ordinary_retirement"));
                delete_payload.insert("checkpoint_writer_epoch".into(), json!(writer_epoch));
                let del_cmd = bounded_swarm_command_id(
                    format!("{cmd_prefix}:retire-prev"),
                    "swarm-retire-prev",
                    owner_user_id,
                    json!([cmd_prefix, attempt_id, &canonical, prev_run_id]),
                );
                if let Ok(reply) = client.command(
                    "swarm.session.delete_exact",
                    Some(&delete_payload),
                    Some(&del_cmd),
                    None,
                ) {
                    if reply["deleted"] == Value::Bool(true) {
                        return canonical;
                    }
                }
            }
        }
    }
    sibling
}

/// Admit a resident Swarm session header using exact lifecycle `save_mode: "launch"`.
///
/// Using exact launch mode satisfies the storage authority contract on keys that
/// have ever retired a prior run via `swarm.session.delete_exact` (where both
/// TofuDB and SQL authority set `key_has_lifecycle == true` and refuse legacy
/// un-fenced `swarm.session.save` calls with `database_conflict`).
///
/// If a concurrent `spawn_agents` call wins the canonical slot between
/// `allocate_admitted_swarm_key` and `swarm.session.save`, deterministically fall
/// back once to the isolated sibling slot `swarm:{owner}:{conv}:{run_tag}`.
#[allow(clippy::too_many_arguments)]
pub(super) fn admit_admitted_swarm_session(
    client: &StorageV2Client,
    swarms: &SwarmSessionRegistry,
    owner_user_id: u64,
    conversation_id: &str,
    attempt_id: &str,
    call_id: &str,
    run_id: &str,
    run_digest: &str,
    cmd_prefix: &str,
    session_specs: &[Value],
    session_config: &Value,
    now: u64,
) -> Result<String, StorageError> {
    let (canonical, sibling) =
        admitted_swarm_keys(owner_user_id, conversation_id, attempt_id, run_digest);
    let initial_key = allocate_admitted_swarm_key(
        client,
        swarms,
        owner_user_id,
        conversation_id,
        attempt_id,
        run_digest,
        cmd_prefix,
    );
    let save_for_key = |key: &str, suffix: &str| {
        let payload = json!({
            "swarm_key": key,
            "conv_id": conversation_id,
            "task_id": run_id,
            "save_mode": "launch",
            "status": "running",
            "specs": session_specs,
            "config": session_config,
            "now_ms": now,
        });
        let cmd_id = bounded_swarm_command_id(
            format!("{cmd_prefix}:{suffix}"),
            "swarm-session-start",
            owner_user_id,
            json!([cmd_prefix, attempt_id, call_id, suffix]),
        );
        client.command(
            "swarm.session.save",
            payload.as_object(),
            Some(&cmd_id),
            None,
        )
    };
    match save_for_key(&initial_key, "session-start") {
        Ok(_) => Ok(initial_key),
        Err(err) if err.code == "database_conflict" && initial_key == canonical => {
            save_for_key(&sibling, "session-start-sibling").map(|_| sibling)
        }
        Err(err) => Err(err),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::sync::Arc;

    use serde_json::{json, Value};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{swarm_archive, ClientConfig, KnownCredentialRedactor};

    use super::*;
    use crate::engine::cancel::CancelToken;
    use crate::engine::resident::ActiveTurnRegistry;
    use crate::engine::serve::swarm_native::{persist_admitted_agent_outcome, ParsedSubagentSpec};
    use crate::engine::tools::storage_tools::{tool_manage_agents, StorageToolContext};
    use crate::engine::types::ToolRun;

    #[test]
    fn allocate_admitted_swarm_key_uses_delete_exact_to_reclaim_terminated_slot() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        drop(Engine::initialize(&db_dir).unwrap());
        let secret = b"swarm-delete-exact-test-secret-0123456789";
        let owner = 1u64;
        let cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
        let (lease, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        let (ready, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(cfg, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let swarms = SwarmSessionRegistry::new();
        let registry = ActiveTurnRegistry::new();
        let conv_id = "conv-reclaim-1";
        let canonical = format!("swarm:{owner}:{conv_id}");
        let prev_run = "run-prev-1";

        // 1. Seed a legacy terminated Swarm session + agent outcome via
        //    `persist_admitted_agent_outcome` (read-only -> canonical archive).
        client
            .command(
                "swarm.session.save",
                json!({
                    "swarm_key": canonical,
                    "conv_id": conv_id,
                    "task_id": prev_run,
                    "status": "running",
                    "specs": [{"id": "r1", "role": "researcher", "objective": "audit"}],
                    "config": {"user_id": owner, "run_id": prev_run},
                    "now_ms": 1000,
                })
                .as_object(),
                Some("seed-s1"),
                None,
            )
            .unwrap();
        let spec = ParsedSubagentSpec {
            agent_id: "r1".into(),
            role: "researcher".into(),
            objective: "audit".into(),
            depends_on: Vec::new(),
            model_tier: "default".into(),
            project_path: None,
            isolation: "read_only".into(),
            auto_land: false,
            verification_command: None,
            runtime: "native".into(),
            external_model: None,
        };
        let rich_result = json!({
            "status": "completed",
            "final_answer": "all clear",
            "rounds_used": 2,
            "runtime": "native",
            "workspace": "/tmp/ws",
            "model": "gpt-5.4",
        });
        persist_admitted_agent_outcome(
            &client,
            &swarms,
            &registry,
            owner,
            conv_id,
            &canonical,
            prev_run,
            &spec,
            None,
            "completed",
            2,
            &rich_result,
            "wave1",
        )
        .unwrap();
        client
            .command(
                "swarm.session.terminate",
                json!({"swarm_key": canonical, "now_ms": 1005}).as_object(),
                Some("term-s1"),
                None,
            )
            .unwrap();

        // 2. Allocating for Wave 2 retires Wave 1 via `swarm.session.delete_exact`
        //    and reclaims the canonical slot (which permanently sets
        //    `key_has_lifecycle = true` in TofuDB).
        let allocated = allocate_admitted_swarm_key(
            &client,
            &swarms,
            owner,
            conv_id,
            "att-wave-2",
            "abcdef1234567890",
            "wave2",
        );
        assert_eq!(
            allocated, canonical,
            "terminated canonical slot must be reclaimed cleanly via swarm.session.delete_exact"
        );
        let after_session = client
            .query(
                "swarm.session.get",
                json!({"swarm_key": canonical, "user_id": owner, "include_agents": false})
                    .as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            after_session.is_null(),
            "old session header must be deleted"
        );
        let sealed_archive = client
            .query(
                "record.get",
                json!({
                    "namespace": swarm_archive::NAMESPACE,
                    "key": swarm_archive::key(owner as i64, prev_run, "r1"),
                    "user_id": owner as i64,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            sealed_archive["value"]["sealedByTeardown"],
            json!(true),
            "swarm.session.delete_exact must seal the prior run's archive"
        );

        // 3. Wave 2 admission MUST succeed on the already-wedged canonical slot
        //    (regression test for `Swarm session admission failed (database_conflict)`).
        let wave2_run = "run-wave-2-reclaimed";
        let wave2_digest = "22222222222222222222222222222222";
        let wave2_specs = vec![json!({
            "id": "r2",
            "agent_id": "r2",
            "role": "researcher",
            "objective": "audit wave 2",
        })];
        let wave2_cfg = json!({"user_id": owner, "run_id": wave2_run});
        let admitted_wave2_key = admit_admitted_swarm_session(
            &client,
            &swarms,
            owner,
            conv_id,
            "att-wave-2",
            "call-wave-2",
            wave2_run,
            wave2_digest,
            "swarm-wave2",
            &wave2_specs,
            &wave2_cfg,
            2000,
        )
        .expect("Wave 2 save_mode=launch must succeed on a delete_exact-reclaimed canonical slot");
        assert_eq!(admitted_wave2_key, canonical);

        // 4. Fenced agent writes, manage_agents update/stop/terminate, and Wave 3
        //    reclamation must all succeed on the lifecycle-managed canonical slot.
        let wave2_spec = ParsedSubagentSpec {
            agent_id: "r2".into(),
            role: "researcher".into(),
            objective: "audit wave 2".into(),
            depends_on: Vec::new(),
            model_tier: "default".into(),
            project_path: None,
            isolation: "read_only".into(),
            auto_land: false,
            verification_command: None,
            runtime: "native".into(),
            external_model: None,
        };
        persist_admitted_agent_outcome(
            &client,
            &swarms,
            &registry,
            owner,
            conv_id,
            &canonical,
            wave2_run,
            &wave2_spec,
            None,
            "completed",
            1,
            &rich_result,
            "wave2",
        )
        .unwrap();

        let mgmt_ctx = StorageToolContext {
            client: &client,
            owner_user_id: owner,
            conversation_id: conv_id,
            task_id: "att-wave-2",
            turn_id: "turn-wave-2",
            call_id: "call-mgmt-term",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        match tool_manage_agents(
            &mgmt_ctx,
            &json!({"action": "terminate"}),
            &CancelToken::new(),
        ) {
            ToolRun::Finished { output, is_error } => {
                assert!(
                    !is_error,
                    "manage_agents(terminate) on lifecycle-managed session failed: {output}"
                );
            }
            other => panic!("unexpected manage_agents(terminate) result: {other:?}"),
        }

        // Wave 3 reclaims Wave 2 and admits cleanly via exact launch mode.
        let wave3_run = "run-wave-3-reclaimed";
        let wave3_digest = "33333333333333333333333333333333";
        let wave3_specs = vec![json!({
            "id": "r3",
            "agent_id": "r3",
            "role": "researcher",
            "objective": "audit wave 3",
        })];
        let wave3_cfg = json!({"user_id": owner, "run_id": wave3_run});
        let admitted_wave3_key = admit_admitted_swarm_session(
            &client,
            &swarms,
            owner,
            conv_id,
            "att-wave-3",
            "call-wave-3",
            wave3_run,
            wave3_digest,
            "swarm-wave3",
            &wave3_specs,
            &wave3_cfg,
            3000,
        )
        .expect("Wave 3 must reclaim Wave 2 and launch cleanly on canonical slot");
        assert_eq!(admitted_wave3_key, canonical);

        // Verify `manage_agents(action="update")` and `action="stop"` persist cleanly with fences.
        let update_ctx = StorageToolContext {
            client: &client,
            owner_user_id: owner,
            conversation_id: conv_id,
            task_id: "att-wave-3",
            turn_id: "turn-wave-3",
            call_id: "call-mgmt-update",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        match tool_manage_agents(
            &update_ctx,
            &json!({"action": "update", "agent_id": "r3", "status": "running", "summary": "in flight"}),
            &CancelToken::new(),
        ) {
            ToolRun::Finished { output, is_error } => {
                assert!(
                    !is_error,
                    "manage_agents(update) on lifecycle-managed session failed: {output}"
                );
            }
            other => panic!("unexpected manage_agents(update) result: {other:?}"),
        }
        let stop_ctx = StorageToolContext {
            client: &client,
            owner_user_id: owner,
            conversation_id: conv_id,
            task_id: "att-wave-3",
            turn_id: "turn-wave-3",
            call_id: "call-mgmt-stop-r3",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        match tool_manage_agents(
            &stop_ctx,
            &json!({"action": "stop", "agent_id": "r3"}),
            &CancelToken::new(),
        ) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "manage_agents(stop) failed: {output}");
                let parsed: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(parsed["results"][0]["persisted"], json!(true));
            }
            other => panic!("unexpected manage_agents(stop) result: {other:?}"),
        }

        // 5. While Wave 3 is running on `canonical`, a concurrent Wave 4 call
        //    must isolate onto its sibling slot cleanly without `database_conflict`.
        let wave4_run = "run-wave-4-concurrent";
        let wave4_digest = "44444444444444444444444444444444";
        let wave4_specs = vec![json!({
            "id": "r4",
            "agent_id": "r4",
            "role": "researcher",
            "objective": "audit wave 4",
        })];
        let wave4_cfg = json!({"user_id": owner, "run_id": wave4_run});
        let admitted_wave4_key = admit_admitted_swarm_session(
            &client,
            &swarms,
            owner,
            conv_id,
            "att-wave-4",
            "call-wave-4",
            wave4_run,
            wave4_digest,
            "swarm-wave4",
            &wave4_specs,
            &wave4_cfg,
            4000,
        )
        .expect("concurrent Wave 4 must fall back to isolated sibling slot without conflict");
        assert_eq!(
            admitted_wave4_key,
            format!("{canonical}:{}", &wave4_digest[..12])
        );

        drop(client);
        drop(lease);
        let _ = worker.join();
    }
}
