"""Single-path Rust vertical cutover invariants for `packages/tofu-swarm` and `lib/swarm/`."""
from __future__ import annotations

import json
from pathlib import Path
import re
import subprocess
import types

import pytest

from lib.swarm import _rust_bridge
from lib.swarm.agent import flow_canonical_public_round, flow_structured_result_meta
from lib.swarm.artifact_store import ArtifactStore
from lib.swarm.execution_gate import SwarmExecutionAccounting
from lib.swarm.liveness import ProgressBeacon
from lib.swarm.planner import AgentDependencyCycleError, resolve_execution_order
from lib.swarm.presentation_budget import (
    bounded_browser_tool_timeline,
    swarm_snapshot_for_browser,
)
from lib.swarm.registry import resolve_spawnable_role
from lib.swarm.restart_recovery import (
    checkpoint_recovery_error,
    settle_interrupted_tool_round,
)
from lib.swarm.result_format import compress_result, format_sub_results_for_master
from lib.swarm.retained_launch import classify_launch
from lib.swarm.scheduler import StreamingScheduler
from lib.swarm.snapshot import filter_snapshot, stamp_round
from lib.swarm.spawn_contracts import (
    expand_agent_templates,
    parse_structured_answer,
    validate_output_schema,
)
from lib.swarm.types import SubAgentResult, SubTaskSpec

pytestmark = pytest.mark.unit

_LIB_SWARM_DIR = Path(__file__).resolve().parents[2] / "lib" / "swarm"


def test_zero_dual_python_fallbacks_remain_in_lib_swarm():
    forbidden = re.compile(
        r"\bimport\s+tofu_swarm\b"
        r"|\bdef\s+_python_[a-zA-Z0-9_]+\b"
        r"|\b_custom_backend\b"
    )
    offenders: dict[str, list[str]] = {}
    for py_file in sorted(_LIB_SWARM_DIR.rglob("*.py")):
        matches = forbidden.findall(py_file.read_text(encoding="utf-8"))
        if matches:
            offenders[str(py_file.relative_to(_LIB_SWARM_DIR))] = matches
    assert offenders == {}


def test_cli_single_shot_subcommands_cover_all_rust_domains():
    cli = _rust_bridge.resolve_cli_bin()

    ver = subprocess.run([cli, "--version"], capture_output=True, text=True, check=True)
    assert ver.stdout.strip().startswith("tofu-swarm-cli ")

    cases: list[tuple[str, dict]] = [
        ("health", {}),
        (
            "dag",
            {
                "action": "resolve_execution_order",
                "specs": [
                    {"id": "b", "depends_on": ["a"]},
                    {"id": "a", "depends_on": []},
                ],
            },
        ),
        (
            "contracts",
            {
                "action": "validate_output_schema",
                "schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}},
            },
        ),
        (
            "presentation",
            {
                "action": "safe_flow_image_uri",
                "value": "data:image/png;base64,iVBORw0KGgo=",
            },
        ),
        (
            "result_format",
            {
                "action": "compress_result",
                "text": "concise summary",
                "max_chars": 100,
                "role": "research",
            },
        ),
        (
            "registry",
            {
                "action": "resolve_spawnable_role",
                "name": "coder",
            },
        ),
        (
            "snapshot",
            {
                "action": "filter_snapshot",
                "snapshot": {
                    "agents": [
                        {"id": "a1", "status": "completed"},
                        {"id": "a2", "status": "running"},
                    ]
                },
                "keep_ids": ["a1"],
            },
        ),
        (
            "artifact_store",
            {
                "action": "format_artifact_summary",
                "items": [
                    [
                        "notes",
                        {
                            "content": "hello world",
                            "writer": "a1",
                            "timestamp": 1.0,
                            "size": 11,
                            "tags": ["plan"],
                        },
                    ]
                ],
                "max_preview": 60,
            },
        ),
        (
            "messages",
            {
                "action": "html_escape",
                "text": "<tag attr='1'>a & b</tag>",
            },
        ),
        (
            "recovery",
            {
                "action": "continuation_command_id",
                "conversation_id": "conv-1",
                "source_turn_id": "turn-1",
                "continuation_kind": "swarm_complete",
            },
        ),
        (
            "execution",
            {
                "action": "env_truthy",
                "raw": "yes",
            },
        ),
    ]

    for op_name, payload in cases:
        proc = subprocess.run(
            [cli, op_name, "--json", json.dumps(payload)],
            capture_output=True,
            text=True,
            check=True,
        )
        decoded = json.loads(proc.stdout)
        if op_name == "health":
            assert decoded == {"ok": True, "crate": "tofu-swarm"}
        elif op_name == "dag":
            assert decoded["ok"] is True
            assert decoded["waves"] == [["a"], ["b"]]
        elif op_name == "contracts":
            assert decoded["ok"] is True
        elif op_name == "presentation":
            assert decoded == "data:image/png;base64,iVBORw0KGgo="
        elif op_name == "result_format":
            assert decoded == "concise summary"
        elif op_name == "registry":
            assert decoded == "coder"
        elif op_name == "snapshot":
            assert [a["id"] for a in decoded["agents"]] == ["a1"]
        elif op_name == "artifact_store":
            assert "notes" in decoded
        elif op_name == "messages":
            assert "&lt;tag" in decoded and "&amp;" in decoded
        elif op_name == "recovery":
            assert isinstance(decoded, str) and len(decoded) >= 8
        elif op_name == "execution":
            assert decoded is True


def test_persistent_jsonl_daemon_reuses_single_process():
    health = _rust_bridge.call("health", {})
    assert health == {"ok": True, "crate": "tofu-swarm"}
    epoch = _rust_bridge.daemon_epoch()
    assert epoch >= 1
    assert resolve_spawnable_role("coder") == "coder"
    assert compress_result("abc", max_chars=50) == "abc"
    assert _rust_bridge.daemon_epoch() == epoch


def test_rust_bridge_fails_closed_when_binary_is_missing(tmp_path):
    missing = tmp_path / "does-not-exist-tofu-swarm-cli"
    _rust_bridge.set_cli_bin(missing)
    try:
        with pytest.raises(RuntimeError, match="not executable"):
            resolve_execution_order([SubTaskSpec(id="a", role="general", objective="x")])
        with pytest.raises(RuntimeError, match="not executable"):
            validate_output_schema({"type": "object"})
        with pytest.raises(RuntimeError, match="not executable"):
            swarm_snapshot_for_browser({"agents": [{"id": "a1", "toolCalls": []}]})
        with pytest.raises(RuntimeError, match="not executable"):
            compress_result("hello", max_chars=20)
        with pytest.raises(RuntimeError, match="not executable"):
            ArtifactStore().put("k", "v")
        with pytest.raises(RuntimeError, match="not executable"):
            SwarmExecutionAccounting().acquire("owner-1")
    finally:
        _rust_bridge.set_cli_bin(None)

    # Recovers cleanly once explicit override is cleared.
    assert _rust_bridge.call("health", {}) == {"ok": True, "crate": "tofu-swarm"}


def test_rust_backed_swarm_engines_end_to_end():
    # 1. DAG topological planning & cycle detection
    waves = resolve_execution_order(
        [
            SubTaskSpec(id="c", role="general", objective="combine", depends_on=["a", "b"]),
            SubTaskSpec(id="a", role="research", objective="part a"),
            SubTaskSpec(id="b", role="coder", objective="part b"),
        ]
    )
    assert [[s.id for s in w] for w in waves] == [["a", "b"], ["c"]]
    with pytest.raises(AgentDependencyCycleError):
        resolve_execution_order(
            [
                SubTaskSpec(id="x", role="general", objective="x", depends_on=["y"]),
                SubTaskSpec(id="y", role="general", objective="y", depends_on=["x"]),
            ]
        )

    # 2. Spawn templates & output schema contract validation
    expanded = expand_agent_templates(
        {"worker": {"role": "coder", "objective": "Audit module"}},
        [{"template": "worker", "id": "w1", "params": {"target": "auth.py"}}],
    )
    assert expanded[0]["role"] == "coder"
    assert expanded[0]["objective"] == "Audit module\n\n## Parameters\n- target: auth.py"
    schema = {
        "type": "object",
        "properties": {"status": {"type": "string"}},
        "required": ["status"],
        "additionalProperties": False,
    }
    assert validate_output_schema(schema) == schema
    parsed, err = parse_structured_answer('```json\n{"status": "green"}\n```', schema)
    assert err == ""
    assert parsed == {"status": "green"}

    # 3. Presentation budget & timeline bounding
    tl_calls, tl_omitted = bounded_browser_tool_timeline(
        [{"toolName": "read_file", "argsBrief": "a.py", "preview": "x" * 5000}]
    )
    assert tl_omitted == 0
    assert len(tl_calls) == 1
    assert len(tl_calls[0]["preview"]) < 5000
    snap = swarm_snapshot_for_browser(
        {
            "run_id": "run-1",
            "agents": [
                {
                    "id": "a1",
                    "role": "coder",
                    "status": "completed",
                    "toolCalls": [{"toolName": "grep", "preview": "y" * 5000}],
                }
            ],
        }
    )
    assert snap["run_id"] == "run-1"
    assert len(snap["agents"][0]["toolCalls"][0]["preview"]) < 5000

    # 4. Result formatting
    formatted = format_sub_results_for_master(
        [
            (
                SubTaskSpec(id="a1", role="coder", objective="fix bug"),
                SubAgentResult(status="completed", final_answer="Fixed null check."),
            )
        ]
    )
    assert "[coder] fix bug" in formatted and "Fixed null check." in formatted

    # 5. Stateful ArtifactStore (TTL + char eviction)
    store = ArtifactStore(max_total_chars=20)
    store.put("first", "0123456789", writer_id="a1", tags=["draft"])
    store.put("second", "abcdefghij", writer_id="a2", tags=["final"])
    assert store.has("first") and store.has("second")
    assert store.list_keys(tag="final") == ["second"]
    store.put("third", "0123456789", writer_id="a3")
    assert not store.has("first")
    assert store.get("third") == "0123456789"
    assert "third" in store.summary()

    # 6. Design Principle 3 Execution Accounting (zero CPU/RAM ceiling)
    gate = SwarmExecutionAccounting(capacity=2, waiter_capacity=1)
    assert gate.capacity == 0
    for idx in range(12):
        gate.acquire(f"owner-{idx}")
    assert gate.snapshot()["active"] == 12
    for idx in range(12):
        gate.release(f"owner-{idx}")
    assert gate.snapshot()["active"] == 0

    # 7. ProgressBeacon
    beacon = ProgressBeacon(stall_timeout=60.0)
    beacon.touch("a1", "reading files")
    assert "a1" in beacon.tracked_agents()
    assert beacon.is_making_progress("a1") is True
    assert "agents=1" in beacon.describe()
    beacon.forget("a1")
    assert "a1" not in beacon.tracked_agents()

    # 8. Snapshot stamping & filtering
    round_entry: dict = {
        "toolName": "spawn_agents",
        "toolContent": json.dumps({"swarm_run_id": "r1", "agents": [{"id": "a1"}]}),
    }
    assert stamp_round(
        round_entry,
        {
            "swarm_run_id": "r1",
            "version": 3,
            "agents": [
                {"id": "a1", "status": "completed", "final_answer": "done"},
                {"id": "a2", "status": "running"},
            ],
        },
    ) is True
    assert round_entry["_swarmSnapshot"]["version"] == 3
    # Older version must not overwrite a newer stamped snapshot.
    assert stamp_round(
        round_entry,
        {"swarm_run_id": "r1", "version": 2, "agents": [{"id": "a1", "status": "running"}]},
    ) is False
    assert round_entry["_swarmSnapshot"]["version"] == 3
    filtered = filter_snapshot(
        {
            "agents": [
                {"id": "a1", "status": "completed"},
                {"id": "a2", "status": "failed"},
            ]
        },
        ["a2"],
    )
    assert [a["id"] for a in filtered["agents"]] == ["a2"]

    # 9. Restart recovery & retained launch classification
    interrupted = {
        "status": "running",
        "tool_timeline": [{"tool": "run_command", "status": "running"}],
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [{"id": "tc-1", "function": {"name": "run_command", "arguments": "{}"}}],
            }
        ],
    }
    assert checkpoint_recovery_error({"status": "completed"}) == ""
    settled_msgs = settle_interrupted_tool_round(interrupted)
    assert settled_msgs[-1]["role"] == "tool"
    assert settled_msgs[-1]["tool_call_id"] == "tc-1"
    launch_reply = json.dumps(
        {
            "status": "async_launched",
            "swarm_run_id": "run-1",
            "swarm_key": "sk-1",
            "agents": [{"id": "c1", "swarm_run_id": "run-1", "conversation_id": "conv-1"}],
        }
    )
    launch = classify_launch(
        launch_reply,
        run_id="c1",
        swarm_key="sk-1",
        conversation_id="conv-1",
    )
    assert launch.state == "accepted"
    assert launch.handle["swarm_run_id"] == "run-1"

    # 10. Agent flow projection
    public_round = flow_canonical_public_round(
        {"toolName": "read_file", "status": "done", "result": {"ok": True}},
        agent_id="a1",
        tool_call_id="tc-1",
        tool_args={"path": "foo.py"},
        tool_content="file contents",
    )
    assert public_round["toolName"] == "read_file"
    meta = flow_structured_result_meta("read_file", [{"ok": True, "path": "foo.py"}])
    assert isinstance(meta, dict)

    # 11. StreamingScheduler Rust DAG execution with dependency injection
    seen_messages: dict[str, list] = {}
    order: list[str] = []

    def _make_agent(spec: SubTaskSpec):
        holder = types.SimpleNamespace(messages=[])

        def _run():
            order.append(spec.id)
            seen_messages[spec.id] = list(holder.messages)
            return SubAgentResult(status="completed", final_answer=f"answer:{spec.id}")

        holder.run = _run
        return holder

    sched = StreamingScheduler(agent_factory=_make_agent, max_parallel=4, default_retries=0)
    try:
        sched.add_specs(
            [
                SubTaskSpec(id="step1", role="research", objective="gather"),
                SubTaskSpec(
                    id="step2",
                    role="coder",
                    objective="implement",
                    depends_on=["step1"],
                ),
            ]
        )
        completed = sched.run_until_idle(timeout=15.0)
    finally:
        sched.shutdown(wait=True, timeout=5.0)

    by_id = {spec.id: res for spec, res in completed}
    assert order == ["step1", "step2"]
    assert by_id["step1"].status == "completed"
    assert by_id["step2"].status == "completed"
    assert any("answer:step1" in str(m.get("content", "")) for m in seen_messages["step2"])
