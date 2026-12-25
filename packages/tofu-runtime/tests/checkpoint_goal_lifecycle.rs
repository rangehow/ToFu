//! Comprehensive behavioral tests for whole-Goal claim, consumption, retired-actor
//! handoff, and bounded checkpoint control registry execution.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
};
use tofu_runtime::{
    checkpoint_control::{CheckpointControlRuntime, Registry},
    checkpoint_goal_claim::{self as claim, ReadAuthority as ClaimAuthority},
    checkpoint_goal_codec::digest,
    checkpoint_goal_consume as consume,
    checkpoint_goal_context::{self as goal_context, ReadAuthority as ContextAuthority},
    checkpoint_journal::{
        ActorHandoff, ActorHandoffSpec, Error, Header, Journal, OwnedLease, ResumeLineage, Scope,
        SnapshotWrite, Store,
    },
};

fn sample_quote() -> Value {
    json!({
        "amounts": {
            "inputTokens": 1000,
            "outputTokens": 200,
            "totalInputTokens": 10000,
            "cacheWriteTokens": 0,
            "cacheReadTokens": 9000,
            "thinkingTokens": 0,
            "costUsd": 0.0068,
            "costCny": 0.0489,
            "inputCostUsd": 0.0025,
            "outputCostUsd": 0.002,
            "cacheWriteCostUsd": 0.0,
            "cacheReadCostUsd": 0.00225,
            "inputCostCny": 0.0181,
            "outputCostCny": 0.01448,
            "cacheWriteCostCny": 0.0,
            "cacheReadCostCny": 0.01629,
            "cacheSavingsUsd": 0.02025,
            "cacheSavingsCny": 0.14661
        },
        "price": {
            "cache_read_multiplier": 0.1,
            "cache_write_multiplier": 1.25,
            "currency": "USD",
            "input": 2.5,
            "margin": 0.125,
            "output": 10.0,
            "prompt_tokens": 10000,
            "usd_to_cny": 7.24
        },
        "credits": {
            "base": 6750,
            "cache_read": 2250,
            "cache_write": 0,
            "input": 2500,
            "margin": 843,
            "output": 2000,
            "total": 7593
        }
    })
}

fn actor_snapshot(task: &str, root: &str) -> Value {
    json!({
        "format": "tofu.native-agent-checkpoint/v1",
        "owner_user_id": 7,
        "task_id": task,
        "epoch": "epoch",
        "binding": "binding",
        "next_round": 1,
        "tool_calls": 1,
        "messages": [
            {"role": "user", "content": "Preserve work"},
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "write-1",
                    "type": "function",
                    "function": {"name": "write_file", "arguments": "{}"}
                }]
            }
        ],
        "usage": [{"prompt_tokens": 10000, "completion_tokens": 200, "cache_read_tokens": 9000}],
        "round_limit": 3,
        "tool_limit": 3,
        "no_progress_limit": 0,
        "failure_limit": 0,
        "tools_pending": true,
        "progress": {
            "codec": "sha256-token-sequence/v1",
            "last_calls": null,
            "last_world": "",
            "last_evidence": null,
            "last_failure": null,
            "no_progress_streak": 0,
            "failure_streak": 0
        },
        "shared_model_account": {
            "format": "tofu.native-shared-account/v1",
            "owner_user_id": 7,
            "root_task_id": root,
            "actor_task_id": task,
            "tokens": 10200,
            "tool_calls": 0,
            "control_tool_calls": 0,
            "model_ordinal": 1,
            "tool_ordinal": 0,
            "complete": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null},
            "counter_policy": {"encoding": "cl100k_base", "output_field": "max_tokens", "wire_model": "alpha-wire"}
        },
        "host_fee_projection": {
            "format": "tofu.native-fee-checkpoint/v1",
            "owner_user_id": 7,
            "tenant_id": "3",
            "task_id": task,
            "logical_model": "alpha",
            "provider_id": "provider-a",
            "wallet_user_id": "",
            "reserved_micro": 0,
            "rounds": [{
                "round": 1,
                "task_id": task,
                "billable_task_id": root,
                "cost": sample_quote()
            }]
        }
    })
}

fn completed_fees(task: &str, root: &str) -> Value {
    json!({
        "format": "tofu.native-actor-fees/v1",
        "owner_user_id": 7,
        "root_task_id": root,
        "actor_task_id": task,
        "tokens": 10200,
        "rounds": [{
            "round": 1,
            "producer_task_id": task,
            "payer_task_id": root,
            "logical_model": "alpha",
            "provider_id": "provider-a",
            "quote": sample_quote()
        }]
    })
}

fn source_cut() -> Value {
    json!({
        "format": "tofu.execution-account-frontier/v1",
        "version": 11,
        "reason": "detached",
        "snapshot": {
            "format": "tofu.execution-budget-snapshot/v1",
            "owner_user_id": 7,
            "root_task_id": "source-root",
            "tokens": 20400,
            "root_tokens": 0,
            "tool_calls": 0,
            "model_ordinal": 2,
            "tool_ordinal": 0,
            "complete": false,
            "settled": true,
            "usage_known": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
        },
        "actors": {
            "source-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
            "pending-a": {"parent_task_id": "source-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}
        },
        "child_ordinal": 2,
        "closed_tokens": 10200,
        "closed_tool_calls": 0,
        "model_requests": []
    })
}

fn target_before_cut() -> Value {
    json!({
        "format": "tofu.execution-account-frontier/v1",
        "version": 2,
        "reason": "attached",
        "snapshot": {
            "format": "tofu.execution-budget-snapshot/v1",
            "owner_user_id": 7,
            "root_task_id": "target-root",
            "tokens": 20400,
            "root_tokens": 0,
            "tool_calls": 0,
            "model_ordinal": 2,
            "tool_ordinal": 0,
            "complete": false,
            "settled": true,
            "usage_known": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
        },
        "actors": {
            "target-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
            "target-a": {"parent_task_id": "target-root", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0}
        },
        "child_ordinal": 1,
        "closed_tokens": 10200,
        "closed_tool_calls": 0,
        "model_requests": [],
        "recovery": {
            "source_root_task_id": "source-root",
            "source_frontier_version": 11,
            "pending_actors": {
                "pending-a": {"parent_task_id": "source-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}
            }
        }
    })
}

fn target_rebound_cut() -> Value {
    json!({
        "format": "tofu.execution-account-frontier/v1",
        "version": 3,
        "reason": "actor_rebound",
        "snapshot": {
            "format": "tofu.execution-budget-snapshot/v1",
            "owner_user_id": 7,
            "root_task_id": "target-root",
            "tokens": 20400,
            "root_tokens": 0,
            "tool_calls": 0,
            "model_ordinal": 2,
            "tool_ordinal": 0,
            "complete": false,
            "settled": true,
            "usage_known": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
        },
        "actors": {
            "target-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
            "target-a": {"parent_task_id": "target-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}
        },
        "child_ordinal": 1,
        "closed_tokens": 10200,
        "closed_tool_calls": 0,
        "model_requests": [],
        "recovery": {
            "source_root_task_id": "source-root",
            "source_frontier_version": 11,
            "pending_actors": {}
        },
        "actor_rebinding": {
            "source_task_id": "pending-a",
            "target_task_id": "target-a"
        }
    })
}

fn wallet_invoice() -> Value {
    json!({
        "format": "tofu.native-billing/v1",
        "task_id": "source-root",
        "owner_user_id": 7,
        "wallet_user_id": "wallet-7",
        "model": "alpha",
        "reserved_micro": 100000,
        "componentsMicro": {
            "input": 5000,
            "output": 4000,
            "cache_read": 4500,
            "cache_write": 0,
            "baseMicro": 13500,
            "marginMicro": 1686,
            "totalMicro": 15186
        },
        "roundCount": 2
    })
}

fn cost_invoice() -> Value {
    json!({
        "format": "tofu.native-aggregate-cost/v1",
        "task_id": "source-root",
        "owner_user_id": 7,
        "model": "alpha",
        "componentsMicro": {
            "input": 5000,
            "output": 4000,
            "cache_read": 4500,
            "cache_write": 0,
            "baseMicro": 13500,
            "marginMicro": 1686,
            "totalMicro": 15186
        },
        "roundCount": 2
    })
}

fn birth_identity(root: &str, task: &str) -> Value {
    json!({
        "user_id": 7,
        "conversation_id": "conversation",
        "parent_task_id": root,
        "child_task_id": task,
        "archive_scope": format!("invocation:7:{task}")
    })
}

fn completion_binding(root: &str, task: &str, nonce: &str) -> Value {
    json!({
        "format": "tofu.flow.invocation-completion/v1",
        "nonce": nonce,
        "account_root_task_id": root,
        "identity": birth_identity(root, task)
    })
}

#[derive(Default)]
struct GoalFixture {
    runs: BTreeMap<String, (Value, Value)>,
    events: BTreeMap<(String, u64), Value>,
    attempts: BTreeMap<String, Value>,
    turns: BTreeMap<String, Value>,
    records: BTreeMap<String, Value>,
    headers: BTreeMap<String, (u64, Value)>,
    snapshots: BTreeMap<String, Value>,
    wallet: Option<String>,
    ledger: BTreeMap<(String, String, String, String), Value>,
}

impl GoalFixture {
    fn new(wallet_mode: bool) -> Self {
        let mut f = Self::default();
        f.runs.insert(
            "goal_source-root".into(),
            (
                json!({
                    "id": "goal_source-root",
                    "owner": 7,
                    "tenant_label": "3",
                    "created_by": "chat_goal_mode",
                    "orch_id": "chat-goal:conversation",
                    "input": "objective",
                    "definition": {"same": true}
                }),
                json!({
                    "status": "error",
                    "next_event_sequence": 4,
                    "error": {"kind": "worker_lost", "source": "orchestration.startup_recovery"}
                }),
            ),
        );
        f.runs.insert(
            "goal_target-root".into(),
            (
                json!({
                    "id": "goal_target-root",
                    "owner": 7,
                    "tenant_label": "3",
                    "created_by": "chat_goal_mode",
                    "orch_id": "chat-goal:conversation",
                    "input": "objective",
                    "definition": {"same": true}
                }),
                json!({"status": "running", "next_event_sequence": 3, "error": null}),
            ),
        );

        let src_fee_account = if wallet_mode {
            json!({"mode": "wallet", "wallet_user_id": "wallet-7", "reserved_micro": 100000})
        } else {
            json!({"mode": "cost"})
        };
        let tgt_fee_account = if wallet_mode {
            json!({"mode": "wallet", "wallet_user_id": "wallet-7", "reserved_micro": 50000})
        } else {
            json!({"mode": "cost"})
        };

        // Source run events: 0=start, 1=finished-c completed, 2=pending-a started, 3=account frontier
        f.events.insert(
            ("goal_source-root".into(), 0),
            json!({
                "type": "execution_journal_start",
                "launch_metadata": {
                    "format": "tofu.goal-execution-launch/v2",
                    "launch_id": "launch-src",
                    "owner_user_id": 7,
                    "tenant_id": "3",
                    "run_id": "goal_source-root",
                    "task_id": "source-root",
                    "conversation_id": "conversation",
                    "objective": "objective",
                    "attempt_id": "source-attempt",
                    "turn_id": "source-turn",
                    "launch": {"model": "alpha"},
                    "invocation_policy": {"max": 3},
                    "fee_account": src_fee_account
                }
            }),
        );
        let fin_binding = completion_binding("source-root", "finished-c", &"1".repeat(32));
        let fin_hash = "c".repeat(64);
        let fin_exec_acct = json!({
            "root_task_id": "source-root",
            "owner_user_id": 7,
            "usage_known": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
        });
        f.events.insert(
            ("goal_source-root".into(), 1),
            json!({
                "type": "execution_effect_completed",
                "kind": "agent",
                "key": "effect-c",
                "input_hash": fin_hash,
                "invocation_id": "finished-c",
                "invocation_completion": fin_binding,
                "result": {"ok": true},
                "execution_account": fin_exec_acct
            }),
        );
        let pend_binding = completion_binding("source-root", "pending-a", &"2".repeat(32));
        let pend_hash = "a".repeat(64);
        f.events.insert(
            ("goal_source-root".into(), 2),
            json!({
                "type": "execution_effect_started",
                "kind": "agent",
                "key": "effect-a",
                "input_hash": pend_hash,
                "invocation_id": "pending-a",
                "invocation_completion": pend_binding
            }),
        );
        f.events.insert(
            ("goal_source-root".into(), 3),
            json!({
                "type": "execution_account_frontier",
                "launch_id": "launch-src",
                "frontier": source_cut()
            }),
        );

        // Target run events: 0=start, 1=account frontier, 2=execution_effect_prepared for target-a
        f.events.insert(
            ("goal_target-root".into(), 0),
            json!({
                "type": "execution_journal_start",
                "parent_run_id": "goal_source-root",
                "launch_metadata": {
                    "format": "tofu.goal-execution-launch/v2",
                    "launch_id": "launch-tgt",
                    "owner_user_id": 7,
                    "tenant_id": "3",
                    "run_id": "goal_target-root",
                    "task_id": "target-root",
                    "conversation_id": "conversation",
                    "objective": "objective",
                    "attempt_id": "target-attempt",
                    "turn_id": "target-turn",
                    "launch": {"model": "alpha"},
                    "invocation_policy": {"max": 3},
                    "fee_account": tgt_fee_account
                }
            }),
        );
        f.events.insert(
            ("goal_target-root".into(), 1),
            json!({
                "type": "execution_account_frontier",
                "launch_id": "launch-tgt",
                "frontier": target_before_cut()
            }),
        );
        f.events.insert(
            ("goal_target-root".into(), 2),
            json!({
                "type": "execution_effect_prepared",
                "kind": "agent",
                "key": "effect-a",
                "input_hash": pend_hash,
                "invocation_id": "target-a",
                "invocation_completion": completion_binding("target-root", "target-a", &"3".repeat(32))
            }),
        );

        // Attempts & turns chain
        f.attempts.insert(
            "source-attempt".into(),
            json!({
                "attemptId": "source-attempt",
                "taskId": "source-root",
                "turnId": "source-turn",
                "conversationId": "conversation",
                "status": "interrupted",
                "config": {}
            }),
        );
        f.attempts.insert(
            "target-attempt".into(),
            json!({
                "attemptId": "target-attempt",
                "taskId": "target-root",
                "turnId": "target-turn",
                "conversationId": "conversation",
                "status": "running",
                "operation": "generate",
                "commandId": format!("goal-recovery-{:x}", Sha256::digest(b"goal_source-root")),
                "config": {
                    "_goalRecoverySourceRunId": "goal_source-root",
                    "_goalObjective": "objective",
                    "_turnPrincipalTenantId": "3"
                }
            }),
        );
        f.turns.insert(
            "target-turn".into(),
            json!({
                "currentAttemptId": "target-attempt",
                "status": "running",
                "parentTurnId": "input-turn",
                "laneId": "lane"
            }),
        );
        f.turns.insert(
            "input-turn".into(),
            json!({"actor": "virtual_user", "kind": "continuation", "parentTurnId": "source-turn"}),
        );
        f.turns.insert(
            "source-turn".into(),
            json!({"currentAttemptId": "source-attempt", "laneId": "lane"}),
        );

        // Task records
        f.records.insert(
            "finished-c".into(),
            json!({
                "version": 2,
                "value": {
                    "task_id": "finished-c",
                    "user_id": 7,
                    "conv_id": "conversation",
                    "status": "completed",
                    "child_invocation": birth_identity("source-root", "finished-c"),
                    "flow_invocation_completion": {
                        "admission": {
                            "type": "execution_effect_started",
                            "key": "effect-c",
                            "kind": "agent",
                            "input_hash": fin_hash,
                            "invocation_id": "finished-c",
                            "invocation_completion": fin_binding
                        },
                        "receipt": {
                            "kind": "agent",
                            "input_hash": fin_hash,
                            "invocation_id": "finished-c",
                            "invocation_completion": fin_binding,
                            "result": {"ok": true},
                            "execution_account": fin_exec_acct
                        },
                        "native_fees": completed_fees("finished-c", "source-root")
                    }
                }
            }),
        );
        f.records.insert(
            "pending-a".into(),
            json!({
                "version": 3,
                "value": {
                    "task_id": "pending-a",
                    "user_id": 7,
                    "conv_id": "conversation",
                    "status": "running",
                    "child_invocation": birth_identity("source-root", "pending-a")
                }
            }),
        );
        f.records.insert(
            "target-a".into(),
            json!({
                "version": 1,
                "value": {
                    "task_id": "target-a",
                    "user_id": 7,
                    "conv_id": "conversation",
                    "status": "registered",
                    "child_invocation": birth_identity("target-root", "target-a")
                }
            }),
        );

        // Checkpoint header + snapshot for pending-a
        f.headers.insert(
            "pending-a".into(),
            (
                2,
                json!({
                    "format": "tofu.native-agent-journal/v1",
                    "owner_user_id": 7,
                    "task_id": "pending-a",
                    "epoch": "epoch",
                    "binding": "binding",
                    "phase": "tools_pending",
                    "lease": "old-tok",
                    "lease_generation": 1,
                    "next_round": 1,
                    "writer_process": {"boot_id": "dead-boot", "pid_namespace": 1, "pid": 1, "start_ticks": 1}
                }),
            ),
        );
        f.snapshots.insert(
            "pending-a".into(),
            actor_snapshot("pending-a", "source-root"),
        );

        if wallet_mode {
            f.wallet = Some("wallet-7".into());
            f.ledger.insert(
                (
                    "wallet-7".into(),
                    "reserve".into(),
                    "reserve".into(),
                    "source-root".into(),
                ),
                json!({"amount_micro": -100000}),
            );
            f.ledger.insert(
                (
                    "wallet-7".into(),
                    "native_admission".into(),
                    "reserve".into(),
                    "source-root".into(),
                ),
                json!({"amount_micro": 0}),
            );
            f.ledger.insert(
                (
                    "wallet-7".into(),
                    "reserve".into(),
                    "reserve".into(),
                    "target-root".into(),
                ),
                json!({"amount_micro": -50000}),
            );
            f.ledger.insert(
                (
                    "wallet-7".into(),
                    "native_admission".into(),
                    "reserve".into(),
                    "target-root".into(),
                ),
                json!({"amount_micro": 0}),
            );
        }
        f
    }

    fn claim_payload(&self, wallet_mode: bool) -> Value {
        json!({
            "format": "tofu.native-goal-actor-claim/v1",
            "tenant_id": "3",
            "source_run_id": "goal_source-root",
            "target_attempt_id": "target-attempt",
            "source_cursor": 4,
            "launch_sequence": 0,
            "account_sequence": 3,
            "actors": [
                {"event_sequence": 1, "registration_version": 2},
                {"event_sequence": 2, "registration_version": 3, "checkpoint_version": 2}
            ],
            "invoice": if wallet_mode { wallet_invoice() } else { cost_invoice() }
        })
    }
}

impl ContextAuthority for GoalFixture {
    fn owner(&self) -> u64 {
        7
    }
    fn event(&mut self, run: &str, _label: &str, sequence: u64) -> io::Result<Option<Value>> {
        Ok(self.events.get(&(run.into(), sequence)).cloned())
    }
    fn run(&mut self, run: &str, _label: &str) -> io::Result<Option<(Value, Value)>> {
        Ok(self.runs.get(run).cloned())
    }
    fn attempt(&mut self, id: &str) -> io::Result<Option<Value>> {
        Ok(self.attempts.get(id).cloned())
    }
    fn turn(&mut self, _conversation: &str, id: &str) -> io::Result<Option<Value>> {
        Ok(self.turns.get(id).cloned())
    }
}

impl ClaimAuthority for GoalFixture {
    fn record(&mut self, task: &str) -> Result<Option<Value>, Error> {
        Ok(self.records.get(task).cloned())
    }
    fn header(&mut self, task: &str) -> Result<Option<Header>, Error> {
        Ok(self.headers.get(task).map(|(v, val)| Header {
            version: *v,
            value: val.clone(),
        }))
    }
    fn wallet(&mut self) -> Result<Option<String>, Error> {
        Ok(self.wallet.clone())
    }
    fn ledger(
        &mut self,
        wallet: &str,
        kind: &str,
        reference: &str,
        root: &str,
    ) -> Result<Option<Value>, Error> {
        Ok(self
            .ledger
            .get(&(wallet.into(), kind.into(), reference.into(), root.into()))
            .cloned())
    }
}

#[derive(Default)]
struct MemoryStore {
    rows: Mutex<BTreeMap<(u64, String), (u64, Value, Option<Value>)>>,
    handoff_calls: Mutex<usize>,
    writer_dead: bool,
}

impl Store for MemoryStore {
    fn writer_process(&self) -> Option<Value> {
        Some(json!({"boot_id": "new-boot", "pid_namespace": 1, "pid": 9, "start_ticks": 9}))
    }
    fn writer_quiescent(&self, _: u64, _: &str, _: &Value) -> Result<bool, Error> {
        Ok(self.writer_dead)
    }
    fn header(&self, owner: u64, task: &str) -> Result<Option<Header>, Error> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&(owner, task.into()))
            .map(|(version, value, _)| Header {
                version: *version,
                value: value.clone(),
            }))
    }
    fn snapshot(&self, owner: u64, task: &str, version: u64) -> Result<Option<Value>, Error> {
        let rows = self.rows.lock().unwrap();
        let row = rows.get(&(owner, task.into())).ok_or(Error::Conflict)?;
        if row.0 != version {
            return Err(Error::Conflict);
        }
        Ok(row.2.clone())
    }
    fn compare_exchange(
        &self,
        owner: u64,
        task: &str,
        expected: u64,
        header: &Value,
        snapshot: SnapshotWrite<'_>,
    ) -> Result<u64, Error> {
        let mut rows = self.rows.lock().unwrap();
        let key = (owner, task.into());
        if rows.get(&key).map_or(0, |r| r.0) != expected {
            return Err(Error::Conflict);
        }
        let next_snap = match snapshot {
            SnapshotWrite::Keep => rows.get(&key).and_then(|r| r.2.clone()),
            SnapshotWrite::Replace(v) => Some(v.clone()),
        };
        rows.insert(key, (expected + 1, header.clone(), next_snap));
        Ok(expected + 1)
    }
    fn handoff_retired_actors(
        &self,
        actors: &[ActorHandoff],
        _authorization: &Value,
        _evidence_bytes: usize,
    ) -> Result<(), Error> {
        let mut rows = self.rows.lock().unwrap();
        *self.handoff_calls.lock().unwrap() += 1;
        for actor in actors {
            let src_key = (7, actor.source_task_id.clone());
            let tgt_key = (
                7,
                actor.target_header["task_id"].as_str().unwrap().to_owned(),
            );
            if rows.get(&src_key).map_or(0, |r| r.0) != actor.source_version
                || rows.contains_key(&tgt_key)
            {
                return Err(Error::Conflict);
            }
            let mut retired_src = actor.source_header.clone();
            retired_src["goal_actor_handoff"] = json!({"target_task_id": tgt_key.1});
            rows.insert(src_key, (actor.source_version + 1, retired_src, None));
            rows.insert(
                tgt_key,
                (
                    1,
                    actor.target_header.clone(),
                    Some(actor.target_snapshot.clone()),
                ),
            );
        }
        Ok(())
    }
}

#[test]
fn goal_claim_parse_prepare_collect_finish_retire_and_settlement_for_wallet_and_cost_modes() {
    for wallet_mode in [true, false] {
        let mut fixture = GoalFixture::new(wallet_mode);
        let payload = fixture.claim_payload(wallet_mode);
        let (req, req_digest) = claim::parse_request(&payload, 131_072).unwrap();
        assert_eq!(req_digest.len(), 64);

        let mut remaining = 131_072;
        let ctx = goal_context::context(
            &mut fixture,
            &req.source_run_id,
            &req.target_attempt_id,
            &req.tenant_id,
            req.source_cursor,
            req.launch_sequence,
            req.account_sequence,
            None,
            &mut remaining,
        )
        .unwrap();

        let mut prepared = claim::prepare_records(&mut fixture, &req, ctx, remaining).unwrap();
        assert_eq!(prepared.records.len(), 2);
        assert_eq!(prepared.pending.len(), 1);
        assert!(prepared.pending.contains_key("pending-a"));

        let snap = fixture.snapshots["pending-a"].clone();
        claim::collect_frontiers(&mut prepared, &req, 7, |task| {
            assert_eq!(task, "pending-a");
            Ok(json!({
                "version": 2,
                "phase": "tools_pending",
                "snapshot": snap
            }))
        })
        .unwrap();

        assert_eq!(claim::finish(&prepared, &req), Ok(()));

        // Settlement intent: wallet mode produces deterministic led_* ids; cost mode returns None
        let settlement = claim::settlement(&mut fixture, &req.invoice).unwrap();
        if wallet_mode {
            let intent = settlement.expect("wallet mode produces settlement intent");
            assert_eq!(intent["user_id"], "wallet-7");
            assert_eq!(intent["ref_id"], "source-root");
            assert_eq!(intent["reserved_micro"], 100000);
            assert_eq!(intent["actual_micro"], 15186);
            assert!(intent["release_id"].as_str().unwrap().starts_with("led_"));
            assert!(intent["debit_id"].as_str().unwrap().starts_with("led_"));
        } else {
            assert_eq!(settlement, None);
        }

        // Retire header & build receipt & verify idempotent existing_actors + validate_existing_header
        let cur_header = ClaimAuthority::header(&mut fixture, "pending-a")
            .unwrap()
            .unwrap();
        let retired = claim::retire_header(
            7,
            "pending-a",
            &cur_header,
            &prepared.pending["pending-a"],
            &req,
            &req_digest,
        )
        .unwrap();
        assert_eq!(retired["phase"], "terminal");
        assert_eq!(retired["lease"], Value::Null);
        assert_eq!(
            retired["goal_actor_claim"],
            claim::protected_claim(&req, &req_digest)
        );

        let rec = claim::receipt(
            &req,
            &req_digest,
            &prepared.context,
            vec![json!({"task_id": "pending-a", "source_version": 2, "version": 3})],
        )
        .unwrap();
        assert_eq!(rec["type"], "execution_recovery_claim");
        assert_eq!(rec["successor_run_id"], "goal_target-root");

        let existing = claim::existing_actors(&rec, &req, &req_digest).unwrap();
        assert_eq!(existing.len(), 1);
        let retired_header = Header {
            version: 3,
            value: retired.clone(),
        };
        assert_eq!(
            claim::validate_existing_header(&retired_header, &existing[0], &req, &req_digest),
            Ok(())
        );

        // Tampered digest or unretired header fails validate_existing_header / existing_actors with Conflict
        assert_eq!(
            claim::existing_actors(&rec, &req, &"0".repeat(64)),
            Err(Error::Conflict)
        );
        assert_eq!(
            claim::validate_existing_header(&cur_header, &existing[0], &req, &req_digest),
            Err(Error::Conflict)
        );
    }
}

#[test]
fn goal_claim_refuses_invalid_requests_version_conflicts_and_hidden_wallet_activity() {
    let mut fixture = GoalFixture::new(false);
    let payload = fixture.claim_payload(false);

    // Parse rejections: empty actors, null checkpoint_version, zero budget
    let mut empty_actors = payload.clone();
    empty_actors["actors"] = json!([]);
    assert_eq!(
        claim::parse_request(&empty_actors, 131_072).err(),
        Some(Error::Invalid)
    );
    let mut null_ver = payload.clone();
    null_ver["actors"][0]["checkpoint_version"] = Value::Null;
    assert_eq!(
        claim::parse_request(&null_ver, 131_072).err(),
        Some(Error::Invalid)
    );
    assert_eq!(
        claim::parse_request(&payload, 0).err(),
        Some(Error::Invalid)
    );

    // Version conflict during prepare_records
    let (req, _) = claim::parse_request(&payload, 131_072).unwrap();
    let mut remaining = 131_072;
    let ctx = goal_context::context(
        &mut fixture,
        &req.source_run_id,
        &req.target_attempt_id,
        &req.tenant_id,
        req.source_cursor,
        req.launch_sequence,
        req.account_sequence,
        None,
        &mut remaining,
    )
    .unwrap();
    fixture.records.get_mut("pending-a").unwrap()["version"] = json!(99);
    assert_eq!(
        claim::prepare_records(&mut fixture, &req, ctx, remaining).err(),
        Some(Error::Conflict)
    );

    // Cost-only launch refuses hidden financial activity in ledger
    fixture.wallet = Some("wallet-7".into());
    fixture.ledger.insert(
        (
            "wallet-7".into(),
            "debit".into(),
            "task".into(),
            "source-root".into(),
        ),
        json!({"amount_micro": -500}),
    );
    assert_eq!(
        claim::require_no_financial_activity(&mut fixture, "source-root"),
        Err(Error::Ineligible)
    );
    assert_eq!(
        claim::settlement(&mut fixture, &req.invoice),
        Err(Error::Ineligible)
    );
}

#[test]
fn goal_consume_and_retired_actor_handoff_transfer_atomically_and_fence_conflicts() {
    let mut fixture = GoalFixture::new(true);
    let claim_payload = fixture.claim_payload(true);
    let (claim_req, claim_digest) = claim::parse_request(&claim_payload, 131_072).unwrap();

    // Seed protected claim event at source cursor 4 and retired source header at version 3
    let retired_src_header = json!({
        "format": "tofu.native-agent-journal/v1",
        "owner_user_id": 7,
        "task_id": "pending-a",
        "epoch": "epoch",
        "binding": "binding",
        "phase": "terminal",
        "lease": null,
        "lease_generation": 1,
        "next_round": 1,
        "writer_process": {"boot_id": "dead-boot", "pid_namespace": 1, "pid": 1, "start_ticks": 1},
        "goal_actor_claim": claim::protected_claim(&claim_req, &claim_digest)
    });
    fixture
        .headers
        .insert("pending-a".into(), (3, retired_src_header.clone()));
    fixture.runs.get_mut("goal_source-root").unwrap().1["next_event_sequence"] = json!(5);
    fixture.events.insert(
        ("goal_source-root".into(), 4),
        json!({
            "type": "execution_recovery_claim",
            "successor_run_id": "goal_target-root",
            "native_actor_claim": {
                "format": "tofu.native-goal-actor-claim/v1",
                "request_sha256": claim_digest,
                "target_attempt_id": "target-attempt",
                "source_cursor": 4,
                "account_version": 11,
                "actors": [{"task_id": "pending-a", "source_version": 2, "version": 3}],
                "invoice": claim_req.invoice
            }
        }),
    );

    let auth_payload = json!({
        "format": "tofu.native-goal-actor-handoff/v1",
        "claim_request": claim_payload,
        "target_launch_sequence": 0,
        "target_account_sequence": 1,
        "target_cursor": 3,
        "target_reserved_micro": 50000,
        "actors": [{
            "source_task_id": "pending-a",
            "target_task_id": "target-a",
            "target_registration_version": 1
        }],
        "account_frontiers": [target_rebound_cut()]
    });

    // Validate parse rejects overlapping source/target, bad cursor order, or reserved/cost mismatch
    let mut bad_overlap = auth_payload.clone();
    bad_overlap["actors"][0]["target_task_id"] = json!("pending-a");
    assert_eq!(
        consume::parse(&bad_overlap, 131_072).err(),
        Some(Error::Invalid)
    );

    let mut bad_reserved = auth_payload.clone();
    bad_reserved["target_reserved_micro"] = json!(0);
    assert_eq!(
        consume::parse(&bad_reserved, 131_072).err(),
        Some(Error::Invalid)
    );

    let (auth, parsed_claim, auth_digest) = consume::parse(&auth_payload, 131_072).unwrap();

    // Prepare retired actor via Journal & validate consumption_context, receipt, and transfer_header
    let store = Arc::new(MemoryStore {
        writer_dead: true,
        ..MemoryStore::default()
    });
    store.rows.lock().unwrap().insert(
        (7, "pending-a".into()),
        (
            3,
            retired_src_header.clone(),
            Some(actor_snapshot("pending-a", "source-root")),
        ),
    );
    let target_scope = Scope {
        owner: 7,
        task_id: "target-a".into(),
        epoch: "epoch".into(),
        binding: "binding".into(),
    };
    let spec = ActorHandoffSpec {
        scope: target_scope.clone(),
        source_task_id: "pending-a".into(),
        source_root_task_id: "source-root".into(),
        target_root_task_id: "target-root".into(),
        token: "new-tok".into(),
    };
    let journal = Journal::new(target_scope.clone(), store.as_ref(), 65536, 1024).unwrap();
    let prepared = journal
        .prepare_retired_actor(
            &spec,
            Header {
                version: 3,
                value: retired_src_header.clone(),
            },
            actor_snapshot("pending-a", "source-root"),
            store.writer_process(),
        )
        .unwrap();
    assert_eq!(prepared.target_header["task_id"], "target-a");
    assert_eq!(prepared.target_header["phase"], "tools_pending");
    assert_eq!(prepared.target_header["lease"], "new-tok");
    assert!(prepared.target_header.get("goal_actor_claim").is_none());
    assert_eq!(
        prepared.target_snapshot["shared_model_account"]["root_task_id"],
        "target-root"
    );
    assert_eq!(
        prepared.target_snapshot["host_fee_projection"]["rounds"][0]["billable_task_id"],
        "source-root"
    );

    let mut remaining = 262_144;
    let consume_ctx = consume::consumption_context(
        &mut fixture,
        &auth,
        &parsed_claim,
        std::slice::from_ref(&prepared),
        &mut remaining,
    )
    .unwrap();
    assert!(consume_ctx["preparations"]["target-a"].is_object());

    let receipt =
        consume::consumption_receipt(&auth, &parsed_claim, &auth_digest, &consume_ctx).unwrap();
    assert_eq!(receipt["type"], "execution_recovery_consumed");
    assert_eq!(receipt["request_sha256"], auth_digest);
    assert_eq!(receipt["actors"][0]["target_task_id"], "target-a");

    let transferred_src = consume::transfer_header(
        store.as_ref(),
        7,
        8192,
        65536,
        131_072,
        &prepared,
        &auth.actors[0],
        &parsed_claim,
        &consume_ctx,
        &auth_digest,
        Header {
            version: 3,
            value: retired_src_header.clone(),
        },
        actor_snapshot("pending-a", "source-root"),
    )
    .unwrap();
    assert_eq!(
        transferred_src["goal_actor_handoff"]["target_task_id"],
        "target-a"
    );
    assert_eq!(
        transferred_src["goal_actor_handoff"]["request_sha256"],
        auth_digest
    );
    assert_eq!(
        transferred_src["goal_actor_handoff"]["witness_sha256"],
        digest(&consume_ctx["preparations"]["target-a"], 131_072).unwrap()
    );

    // Verify incoming_witness recognizes the consumed preparation when target-a is later claimed
    fixture
        .headers
        .insert("pending-a".into(), (4, transferred_src.clone()));
    let mut next_claim_req = parsed_claim;
    next_claim_req.source_run_id = "goal_target-root".into();
    next_claim_req.source_cursor = 4;
    next_claim_req.launch_sequence = 0;
    next_claim_req.invoice["task_id"] = json!("target-root");
    fixture
        .events
        .insert(("goal_target-root".into(), 3), receipt);
    let prep_event = fixture.events[&("goal_target-root".into(), 2)].clone();
    let mut wit_rem = 131_072;
    let witness =
        claim::incoming_witness(&mut fixture, &next_claim_req, &prep_event, 2, &mut wit_rem)
            .unwrap();
    assert_eq!(witness["source_task_id"], "pending-a");
    assert_eq!(witness["target_task_id"], "target-a");

    // OwnedLease::handoff_retired_actors: empty specs -> Invalid; valid -> creates target lease & retires source; duplicate -> Conflict
    assert_eq!(
        OwnedLease::handoff_retired_actors(
            Arc::clone(&store) as Arc<dyn Store>,
            vec![],
            &auth_payload,
            65536,
            1024,
            131_072
        )
        .err(),
        Some(Error::Invalid)
    );
    let leases = OwnedLease::handoff_retired_actors(
        Arc::clone(&store) as Arc<dyn Store>,
        vec![spec],
        &auth_payload,
        65536,
        1024,
        131_072,
    )
    .unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(*store.handoff_calls.lock().unwrap(), 1);
    let loaded = leases[0].load().unwrap().unwrap();
    assert_eq!(loaded["task_id"], "target-a");
}

struct ControlRuntime {
    store: Arc<MemoryStore>,
}

impl CheckpointControlRuntime for ControlRuntime {
    fn checkpoint_owner_open(&self, owner: u64) -> Result<(), Error> {
        if owner == 7 {
            Ok(())
        } else {
            Err(Error::Ineligible)
        }
    }
    fn checkpoint_lease(
        &self,
        scope: Scope,
        _header_bytes: usize,
        snapshot_bytes: usize,
        identity_bytes: usize,
        token: &str,
    ) -> Result<OwnedLease, Error> {
        OwnedLease::acquire(
            scope,
            Arc::clone(&self.store) as Arc<dyn Store>,
            snapshot_bytes,
            identity_bytes,
            token,
        )
    }
    fn checkpoint_recover(
        &self,
        scope: Scope,
        _header_bytes: usize,
        snapshot_bytes: usize,
        identity_bytes: usize,
        token: &str,
    ) -> Result<OwnedLease, Error> {
        OwnedLease::recover(
            scope,
            Arc::clone(&self.store) as Arc<dyn Store>,
            snapshot_bytes,
            identity_bytes,
            token,
        )
    }
    fn checkpoint_handoff(
        &self,
        scope: Scope,
        _header_bytes: usize,
        snapshot_bytes: usize,
        identity_bytes: usize,
        token: &str,
        lineage: &ResumeLineage,
    ) -> Result<OwnedLease, Error> {
        OwnedLease::handoff(
            scope,
            Arc::clone(&self.store) as Arc<dyn Store>,
            snapshot_bytes,
            identity_bytes,
            token,
            lineage,
        )
    }
    fn checkpoint_invoice(
        &self,
        _owner: u64,
        _task_id: &str,
        _header_bytes: usize,
    ) -> Result<Option<Value>, Error> {
        Ok(Some(cost_invoice()))
    }
    fn checkpoint_frontier(
        &self,
        _owner: u64,
        _task_id: &str,
        _header_bytes: usize,
        _snapshot_bytes: usize,
        _identity_bytes: usize,
    ) -> Result<Option<Value>, Error> {
        Ok(Some(json!({"phase": "completed"})))
    }
    fn checkpoint_goal_claim(
        &self,
        owner: u64,
        _header_bytes: usize,
        _snapshot_bytes: usize,
        request: &Value,
        _evidence_bytes: usize,
    ) -> Result<Value, Error> {
        self.checkpoint_owner_open(owner)?;
        Ok(json!({"claimed": request["source_run_id"]}))
    }
    fn checkpoint_goal_handoff(
        &self,
        owner: u64,
        _header_bytes: usize,
        snapshot_bytes: usize,
        identity_bytes: usize,
        actors: Vec<ActorHandoffSpec>,
        authorization: &Value,
        evidence_bytes: usize,
    ) -> Result<Vec<OwnedLease>, Error> {
        self.checkpoint_owner_open(owner)?;
        OwnedLease::handoff_retired_actors(
            Arc::clone(&self.store) as Arc<dyn Store>,
            actors,
            authorization,
            snapshot_bytes,
            identity_bytes,
            evidence_bytes,
        )
    }
}

#[test]
fn checkpoint_control_registry_executes_lifecycle_queries_and_idempotent_goal_handoff_retry() {
    let store = Arc::new(MemoryStore {
        writer_dead: true,
        ..MemoryStore::default()
    });
    let runtime = ControlRuntime {
        store: Arc::clone(&store),
    };
    let registry = Registry::new(131_072).unwrap();

    let exec = |op: &str, req: Value| -> Value {
        let bytes = serde_json::to_vec(&req).unwrap();
        let bound = registry.response_bound(op, &bytes).unwrap();
        assert!(bound > 0);
        let out = registry.execute(&runtime, op, &bytes, u64::MAX).unwrap();
        assert!(out.len() <= bound);
        serde_json::from_slice(&out).unwrap()
    };

    // Expired deadline refuses before calling runtime
    let create_req = json!({
        "format": "tofu.native-checkpoint-control/v1",
        "parameters": {
            "owner_user_id": 7,
            "task_id": "task-1",
            "epoch": "ep",
            "binding": "bind",
            "token": "tok-1",
            "header_bytes": 8192,
            "snapshot_bytes": 65536,
            "identity_bytes": 1024
        }
    });
    let err = registry
        .execute(
            &runtime,
            "create",
            &serde_json::to_vec(&create_req).unwrap(),
            1,
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    // Create -> load -> begin -> release -> invoice -> frontier -> goal_claim
    let created = exec("create", create_req);
    assert_eq!(created["accepted"], true);
    let cap_id = created["capability_id"].as_u64().unwrap();
    assert_eq!(registry.live_capabilities().unwrap(), 1);

    let loaded = exec(
        "load",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": cap_id}),
    );
    assert_eq!(loaded["accepted"], true);

    let begun = exec(
        "begin",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": cap_id, "round": 0}),
    );
    assert_eq!(begun["accepted"], true);

    let finished = exec(
        "finish",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": cap_id, "status": "done", "suspended": false}),
    );
    assert_eq!(finished["accepted"], true);
    assert_eq!(registry.live_capabilities().unwrap(), 0);
    let forgotten = exec(
        "forget",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": cap_id}),
    );
    assert_eq!(forgotten["accepted"], true);
    assert_eq!(registry.live_capabilities().unwrap(), 0);

    // Invoice, frontier, and goal_claim stateless queries
    let inv = exec(
        "invoice",
        json!({
            "format": "tofu.native-checkpoint-control/v1",
            "invoice": {"owner_user_id": 7, "task_id": "task-1", "header_bytes": 8192}
        }),
    );
    assert_eq!(inv["accepted"], true);
    assert_eq!(inv["state"]["format"], "tofu.native-aggregate-cost/v1");

    let front = exec(
        "frontier",
        json!({
            "format": "tofu.native-checkpoint-control/v1",
            "frontier": {"owner_user_id": 7, "task_id": "task-1", "header_bytes": 8192, "snapshot_bytes": 65536, "identity_bytes": 1024}
        }),
    );
    assert_eq!(front["accepted"], true);

    let claimed = exec(
        "goal_claim",
        json!({
            "format": "tofu.native-checkpoint-control/v1",
            "goal_claim": {
                "owner_user_id": 7,
                "header_bytes": 8192,
                "snapshot_bytes": 65536,
                "evidence_bytes": 16384,
                "request": {"source_run_id": "goal_src"}
            }
        }),
    );
    assert_eq!(claimed["accepted"], true);
    assert_eq!(claimed["state"]["claimed"], "goal_src");

    // Seed a retired actor source and test idempotent goal_handoff delivery retry
    let retired_src_header = json!({
        "format": "tofu.native-agent-journal/v1",
        "owner_user_id": 7,
        "task_id": "pending-a",
        "epoch": "epoch",
        "binding": "binding",
        "phase": "terminal",
        "lease": null,
        "lease_generation": 1,
        "next_round": 1,
        "writer_process": {"boot_id": "dead-boot", "pid_namespace": 1, "pid": 1, "start_ticks": 1},
        "goal_actor_claim": {
            "source_run_id": "goal_source-root",
            "source_cursor": 4,
            "root_task_id": "source-root",
            "target_attempt_id": "target-attempt",
            "request_sha256": "a".repeat(64)
        }
    });
    store.rows.lock().unwrap().insert(
        (7, "pending-a".into()),
        (
            3,
            retired_src_header,
            Some(actor_snapshot("pending-a", "source-root")),
        ),
    );
    let handoff_req = json!({
        "format": "tofu.native-checkpoint-control/v1",
        "goal_handoff": {
            "owner_user_id": 7,
            "header_bytes": 8192,
            "snapshot_bytes": 65536,
            "identity_bytes": 1024,
            "evidence_bytes": 131072,
            "source_root_task_id": "source-root",
            "target_root_task_id": "target-root",
            "actors": [{
                "source_task_id": "pending-a",
                "task_id": "target-a",
                "epoch": "epoch",
                "binding": "binding",
                "token": "tok-a"
            }],
            "authorization": {"b": 2, "a": 1}
        }
    });
    let first = exec("goal_handoff", handoff_req.clone());
    assert_eq!(first["accepted"], true);
    let first_cap = first["state"]["leases"][0]["capability_id"]
        .as_u64()
        .unwrap();
    assert_eq!(*store.handoff_calls.lock().unwrap(), 1);

    // Exact retry before first member use returns the identical capability without re-hitting storage
    let retry = exec("goal_handoff", handoff_req.clone());
    assert_eq!(retry["accepted"], true);
    assert_eq!(retry["state"]["leases"][0]["capability_id"], first_cap);
    assert_eq!(*store.handoff_calls.lock().unwrap(), 1);

    // Using the capability consumes the group retry receipt; subsequent retry conflicts in storage
    let load_cap = exec(
        "load",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": first_cap}),
    );
    assert_eq!(load_cap["accepted"], true);
    let after_use = exec("goal_handoff", handoff_req);
    assert_eq!(after_use["accepted"], false);
    assert_eq!(after_use["error"], "conflict");
}

#[test]
fn checkpoint_control_registry_cleans_up_terminal_transitions_and_unlocks_finish_io() {
    use std::sync::mpsc;
    use std::time::Duration;

    let store = Arc::new(MemoryStore {
        writer_dead: true,
        ..MemoryStore::default()
    });
    let runtime = ControlRuntime {
        store: Arc::clone(&store),
    };
    let registry = Registry::new(131_072).unwrap();
    let exec = |op: &str, req: Value| -> Value {
        let bytes = serde_json::to_vec(&req).unwrap();
        let out = registry.execute(&runtime, op, &bytes, u64::MAX).unwrap();
        serde_json::from_slice(&out).unwrap()
    };

    // seal cleans up capability immediately without requiring forget
    let c1 = exec(
        "create",
        json!({
            "format": "tofu.native-checkpoint-control/v1",
            "parameters": {
                "owner_user_id": 7, "task_id": "task-seal", "epoch": "ep", "binding": "bind",
                "token": "tok-s", "header_bytes": 8192, "snapshot_bytes": 65536, "identity_bytes": 1024
            }
        }),
    );
    assert_eq!(c1["accepted"], true);
    let cap1 = c1["capability_id"].as_u64().unwrap();
    assert_eq!(registry.live_capabilities().unwrap(), 1);
    let sealed = exec(
        "seal",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": cap1}),
    );
    assert_eq!(sealed["accepted"], true);
    assert_eq!(registry.live_capabilities().unwrap(), 0);

    // release cleans up capability immediately without requiring forget
    let c2 = exec(
        "create",
        json!({
            "format": "tofu.native-checkpoint-control/v1",
            "parameters": {
                "owner_user_id": 7, "task_id": "task-release", "epoch": "ep", "binding": "bind",
                "token": "tok-r", "header_bytes": 8192, "snapshot_bytes": 65536, "identity_bytes": 1024
            }
        }),
    );
    assert_eq!(c2["accepted"], true);
    let cap2 = c2["capability_id"].as_u64().unwrap();
    assert_eq!(registry.live_capabilities().unwrap(), 1);
    let released = exec(
        "release",
        json!({"format": "tofu.native-checkpoint-control/v1", "capability_id": cap2}),
    );
    assert_eq!(released["accepted"], true);
    assert_eq!(registry.live_capabilities().unwrap(), 0);

    // Blocking finish I/O does not hold entry.finish mutex across storage calls.
    struct BlockingFinishStore {
        inner: MemoryStore,
        entered: mpsc::Sender<()>,
        proceed: Mutex<mpsc::Receiver<()>>,
        block_commit: std::sync::atomic::AtomicBool,
    }
    impl tofu_runtime::checkpoint_journal::Store for BlockingFinishStore {
        fn header(
            &self,
            owner: u64,
            task: &str,
        ) -> Result<Option<tofu_runtime::checkpoint_journal::Header>, Error> {
            self.inner.header(owner, task)
        }
        fn snapshot(&self, owner: u64, task: &str, version: u64) -> Result<Option<Value>, Error> {
            self.inner.snapshot(owner, task, version)
        }
        fn compare_exchange(
            &self,
            owner: u64,
            task: &str,
            expected_version: u64,
            header: &Value,
            snapshot: tofu_runtime::checkpoint_journal::SnapshotWrite<'_>,
        ) -> Result<u64, Error> {
            if self.block_commit.load(std::sync::atomic::Ordering::Acquire) {
                let _ = self.entered.send(());
                let _ = self.proceed.lock().unwrap().recv();
            }
            self.inner
                .compare_exchange(owner, task, expected_version, header, snapshot)
        }
    }
    struct BlockingRuntime {
        store: Arc<BlockingFinishStore>,
    }
    impl CheckpointControlRuntime for BlockingRuntime {
        fn checkpoint_owner_open(&self, _owner: u64) -> Result<(), Error> {
            Ok(())
        }
        fn checkpoint_lease(
            &self,
            scope: Scope,
            header_bytes: usize,
            snapshot_bytes: usize,
            identity_bytes: usize,
            token: &str,
        ) -> Result<OwnedLease, Error> {
            let _ = header_bytes;
            OwnedLease::acquire(
                scope,
                Arc::clone(&self.store) as Arc<dyn tofu_runtime::checkpoint_journal::Store>,
                snapshot_bytes,
                identity_bytes,
                token,
            )
        }
        fn checkpoint_recover(
            &self,
            _scope: Scope,
            _header_bytes: usize,
            _snapshot_bytes: usize,
            _identity_bytes: usize,
            _token: &str,
        ) -> Result<OwnedLease, Error> {
            Err(Error::Ineligible)
        }
        fn checkpoint_handoff(
            &self,
            _scope: Scope,
            _header_bytes: usize,
            _snapshot_bytes: usize,
            _identity_bytes: usize,
            _token: &str,
            _lineage: &ResumeLineage,
        ) -> Result<OwnedLease, Error> {
            Err(Error::Ineligible)
        }
        fn checkpoint_frontier(
            &self,
            _owner: u64,
            _task: &str,
            _header_bytes: usize,
            _snapshot_bytes: usize,
            _identity_bytes: usize,
        ) -> Result<Option<Value>, Error> {
            Ok(None)
        }
        fn checkpoint_invoice(
            &self,
            _owner: u64,
            _task: &str,
            _header_bytes: usize,
        ) -> Result<Option<Value>, Error> {
            Ok(None)
        }
        fn checkpoint_goal_claim(
            &self,
            _owner: u64,
            _header_bytes: usize,
            _snapshot_bytes: usize,
            _request: &Value,
            _evidence_bytes: usize,
        ) -> Result<Value, Error> {
            Err(Error::Ineligible)
        }
        fn checkpoint_goal_handoff(
            &self,
            _owner: u64,
            _header_bytes: usize,
            _snapshot_bytes: usize,
            _identity_bytes: usize,
            _specs: Vec<ActorHandoffSpec>,
            _authorization: &Value,
            _evidence_bytes: usize,
        ) -> Result<Vec<OwnedLease>, Error> {
            Err(Error::Ineligible)
        }
    }

    let (enter_tx, enter_rx) = mpsc::channel();
    let (proceed_tx, proceed_rx) = mpsc::channel();
    let bstore = Arc::new(BlockingFinishStore {
        inner: MemoryStore {
            writer_dead: true,
            ..MemoryStore::default()
        },
        entered: enter_tx,
        proceed: Mutex::new(proceed_rx),
        block_commit: std::sync::atomic::AtomicBool::new(false),
    });
    let brt = Arc::new(BlockingRuntime {
        store: Arc::clone(&bstore),
    });
    let breg = Arc::new(Registry::new(131_072).unwrap());
    let created_bytes = serde_json::to_vec(&json!({
        "format": "tofu.native-checkpoint-control/v1",
        "parameters": {
            "owner_user_id": 7, "task_id": "task-block", "epoch": "ep", "binding": "bind",
            "token": "tok-b", "header_bytes": 8192, "snapshot_bytes": 65536, "identity_bytes": 1024
        }
    }))
    .unwrap();
    let created: Value = serde_json::from_slice(
        &breg
            .execute(brt.as_ref(), "create", &created_bytes, u64::MAX)
            .unwrap(),
    )
    .unwrap();
    let bcap = created["capability_id"].as_u64().unwrap();

    bstore
        .block_commit
        .store(true, std::sync::atomic::Ordering::Release);
    let breg1 = Arc::clone(&breg);
    let brt1 = Arc::clone(&brt);
    let t1 = std::thread::spawn(move || {
        let req = serde_json::to_vec(&json!({
            "format": "tofu.native-checkpoint-control/v1",
            "capability_id": bcap,
            "status": "done",
            "suspended": false
        }))
        .unwrap();
        let out = breg1
            .execute(brt1.as_ref(), "finish", &req, u64::MAX)
            .unwrap();
        serde_json::from_slice::<Value>(&out).unwrap()
    });

    // Wait until t1 is blocked inside storage commit.
    enter_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // A conflicting finish call must immediately observe `invalid` without blocking on t1's storage I/O.
    let (conflict_tx, conflict_rx) = mpsc::channel();
    let breg2 = Arc::clone(&breg);
    let brt2 = Arc::clone(&brt);
    let t2 = std::thread::spawn(move || {
        let req = serde_json::to_vec(&json!({
            "format": "tofu.native-checkpoint-control/v1",
            "capability_id": bcap,
            "status": "error",
            "suspended": false
        }))
        .unwrap();
        let out = breg2
            .execute(brt2.as_ref(), "finish", &req, u64::MAX)
            .unwrap();
        conflict_tx
            .send(serde_json::from_slice::<Value>(&out).unwrap())
            .unwrap();
    });
    let conflict_resp = conflict_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("conflicting finish must not block behind in-flight finish I/O");
    assert_eq!(conflict_resp["accepted"], false);
    assert_eq!(conflict_resp["error"], "invalid");
    t2.join().unwrap();

    proceed_tx.send(()).unwrap();
    let fin_resp = t1.join().unwrap();
    assert_eq!(fin_resp["accepted"], true);
    assert_eq!(breg.live_capabilities().unwrap(), 0);
}
