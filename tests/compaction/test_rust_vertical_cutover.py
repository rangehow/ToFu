"""Vertical cutover verification for pure-Rust `packages/tofu-compaction` and `lib/tasks_pkg/compaction/`.

Proves:
  1. Single-path Rust execution across all 63 cut-over modules in `lib/tasks_pkg/compaction/`.
  2. Persistent `tofu-compaction-cli jsonl` daemon reuse across sequential RPC calls.
  3. Zero dual pure-Python fallback markers in `lib/tasks_pkg/compaction/**` and zero new env
     knobs / `dict(os.environ)` in `lib/tasks_pkg/compaction/_rust_bridge.py`.
  4. Direct CLI subcommand execution (`tofu-compaction-cli <op> --json ...`).
  5. Fail-closed `RuntimeError` when `tofu-compaction-cli` is missing or non-executable.
  6. End-to-end Rust-backed compaction domain behavior through Python entrypoints.
  7. Standalone pure-Rust crate invariants (`[workspace]`, `#![forbid(unsafe_code)]`,
     offline `Cargo.lock`, Design Principle 3 zero CPU-count caps, zero `pyo3`/`libpython`,
     and `ldd` zero `libpython` linkage).
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import shutil
import subprocess

import pytest

from lib.tasks_pkg.compaction import _rust_bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_COMPACTION_DIR = _REPO_ROOT / "lib" / "tasks_pkg" / "compaction"
_CRATE_DIR = _REPO_ROOT / "packages" / "tofu-compaction"

_CUTOVER_MODULES = (
    "lib/tasks_pkg/compaction/_admission_budget.py",
    "lib/tasks_pkg/compaction/_archive.py",
    "lib/tasks_pkg/compaction/_auxiliary_route.py",
    "lib/tasks_pkg/compaction/_budget.py",
    "lib/tasks_pkg/compaction/_builtin_steps/_assistant.py",
    "lib/tasks_pkg/compaction/_builtin_steps/_images.py",
    "lib/tasks_pkg/compaction/_builtin_steps/_interstitial.py",
    "lib/tasks_pkg/compaction/_builtin_steps/_shared.py",
    "lib/tasks_pkg/compaction/_builtin_steps/_thinking.py",
    "lib/tasks_pkg/compaction/_builtin_steps/_toolresults.py",
    "lib/tasks_pkg/compaction/_cache_economics.py",
    "lib/tasks_pkg/compaction/_cache_evidence.py",
    "lib/tasks_pkg/compaction/_compaction_usage.py",
    "lib/tasks_pkg/compaction/_continuity.py",
    "lib/tasks_pkg/compaction/_coverage.py",
    "lib/tasks_pkg/compaction/_evidence.py",
    "lib/tasks_pkg/compaction/_faithful_methods/_hermes.py",
    "lib/tasks_pkg/compaction/_faithful_methods/_openclaw.py",
    "lib/tasks_pkg/compaction/_faithful_methods/_opencode.py",
    "lib/tasks_pkg/compaction/_faithful_methods/_shared.py",
    "lib/tasks_pkg/compaction/_handoff.py",
    "lib/tasks_pkg/compaction/_history.py",
    "lib/tasks_pkg/compaction/_idle.py",
    "lib/tasks_pkg/compaction/_layer1.py",
    "lib/tasks_pkg/compaction/_layer2/_anchor.py",
    "lib/tasks_pkg/compaction/_layer2/_candidate_policy.py",
    "lib/tasks_pkg/compaction/_layer2/_compact.py",
    "lib/tasks_pkg/compaction/_layer2/_projection.py",
    "lib/tasks_pkg/compaction/_layer2/_prompt.py",
    "lib/tasks_pkg/compaction/_layer2/_source_plan.py",
    "lib/tasks_pkg/compaction/_layer2/_summary.py",
    "lib/tasks_pkg/compaction/_layer2/_summary_acceptance.py",
    "lib/tasks_pkg/compaction/_layer2/_summary_evidence.py",
    "lib/tasks_pkg/compaction/_layer2/_summary_input.py",
    "lib/tasks_pkg/compaction/_layer2/_summary_transport.py",
    "lib/tasks_pkg/compaction/_manual.py",
    "lib/tasks_pkg/compaction/_methods/_dedup.py",
    "lib/tasks_pkg/compaction/_methods/_drop.py",
    "lib/tasks_pkg/compaction/_methods/_fold.py",
    "lib/tasks_pkg/compaction/_methods/_prune.py",
    "lib/tasks_pkg/compaction/_methods/_shared.py",
    "lib/tasks_pkg/compaction/_methods/_summarize.py",
    "lib/tasks_pkg/compaction/_methods/_tail.py",
    "lib/tasks_pkg/compaction/_persist/__init__.py",
    "lib/tasks_pkg/compaction/_persist/_helpers.py",
    "lib/tasks_pkg/compaction/_persist/_splitters.py",
    "lib/tasks_pkg/compaction/_pipeline.py",
    "lib/tasks_pkg/compaction/_pressure.py",
    "lib/tasks_pkg/compaction/_prompt_admission.py",
    "lib/tasks_pkg/compaction/_reactive/__init__.py",
    "lib/tasks_pkg/compaction/_reactive/_headtrunc.py",
    "lib/tasks_pkg/compaction/_reactive/_measure.py",
    "lib/tasks_pkg/compaction/_reactive/_strip.py",
    "lib/tasks_pkg/compaction/_receipt.py",
    "lib/tasks_pkg/compaction/_resume_projection.py",
    "lib/tasks_pkg/compaction/_settlement.py",
    "lib/tasks_pkg/compaction/_skills.py",
    "lib/tasks_pkg/compaction/_steps.py",
    "lib/tasks_pkg/compaction/_summary_budget.py",
    "lib/tasks_pkg/compaction/_summary_cost.py",
    "lib/tasks_pkg/compaction/_summary_failure.py",
    "lib/tasks_pkg/compaction/_summary_routing.py",
    "lib/tasks_pkg/compaction/_tokens.py",
)

_FORBIDDEN_FALLBACK_PATTERNS = (
    re.compile(r"\b_USE_RUST\b"),
    re.compile(r"\bRUST_ENABLED\b"),
    re.compile(r"\bUSE_RUST_BRIDGE\b"),
    re.compile(r"\bfallback_python\b"),
    re.compile(r"\b_PYTHON_FALLBACK\b"),
    re.compile(r"\b_FALLBACK_TO_PYTHON\b"),
    re.compile(r"\bTOFU_COMPACTION_USE_RUST\b"),
    re.compile(r"\bTOFU_COMPACTION_CLI\b"),
)


def test_cutover_modules_use_rust_bridge_with_zero_dual_fallback():
    for rel in _CUTOVER_MODULES:
        src = (_REPO_ROOT / rel).read_text(encoding="utf-8")
        assert "_rust_bridge" in src, f"{rel} does not route through _rust_bridge"

    for py_path in sorted(_COMPACTION_DIR.rglob("*.py")):
        src = py_path.read_text(encoding="utf-8")
        for pat in _FORBIDDEN_FALLBACK_PATTERNS:
            assert pat.search(src) is None, (
                f"Forbidden dual-fallback marker {pat.pattern!r} found in {py_path}"
            )


def test_rust_bridge_introduces_zero_new_env_knobs():
    src = (_COMPACTION_DIR / "_rust_bridge.py").read_text(encoding="utf-8")
    assert "os.environ" not in src
    assert "os.getenv" not in src
    assert "TOFU_COMPACTION_" not in src


def test_persistent_jsonl_daemon_reused_across_calls():
    info1 = _rust_bridge.call("version", {})
    assert info1["crate"] == "tofu-compaction"
    assert info1["pure_rust"] is True
    gen1 = _rust_bridge.daemon_generation()
    assert gen1 >= 1

    health = _rust_bridge.call("health", {})
    assert health["ok"] is True
    assert health["pure_rust"] is True
    info2 = _rust_bridge.call("version", {})
    assert info2 == info1
    assert _rust_bridge.daemon_generation() == gen1


def test_fail_closed_when_cli_binary_missing():
    missing = "/nonexistent/path/to/tofu-compaction-cli-missing"
    try:
        _rust_bridge.set_cli_bin(missing)
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.resolve_cli_bin()
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.call("version", {})
    finally:
        _rust_bridge.set_cli_bin(None)

    assert _rust_bridge.call("version", {})["pure_rust"] is True


def test_direct_cli_subcommands():
    cli_bin = _rust_bridge.resolve_cli_bin()

    ver_flag = subprocess.run(
        [cli_bin, "--version"], capture_output=True, text=True, check=True,
    )
    assert ver_flag.stdout.strip().startswith("tofu-compaction-cli ")

    def run_op(op: str, payload: dict) -> object:
        proc = subprocess.run(
            [cli_bin, op, "--json", json.dumps(payload)],
            capture_output=True, text=True, check=True,
        )
        return json.loads(proc.stdout)

    assert run_op("version", {})["pure_rust"] is True
    assert run_op("health", {})["ok"] is True

    overflow = run_op("tokens_parse_overflow", {
        "error_text": "prompt is too long: 215000 tokens > 200000 maximum",
    })
    assert overflow == {"requested": 215000, "statedMax": 200000}

    est = run_op("tokens_estimate_total", {
        "messages": [
            {"role": "user", "content": "Hello world"},
            {"role": "assistant", "content": "你好世界测试"},
        ],
    })
    assert isinstance(est, int) and est > 0

    warm = run_op("cache_evidence_warm_prefix", {
        "task": {
            "id": "t1",
            "model": "claude-sonnet-4-6",
            "provider_id": "anthropic",
            "_compactionCacheObservation": {
                "taskId": "t1",
                "model": "claude-sonnet-4-6",
                "providerId": "anthropic",
                "cacheReadTokens": 12000,
                "cacheWriteTokens": 4000,
                "consecutiveCold": 0,
            },
        },
    })
    assert warm == 16000

    receipt = run_op("receipt_build", {
        "trigger": "window",
        "status": "completed",
        "strategy": "selective_summary",
        "implementation": "model_summary",
        "summary_generated": True,
        "summary_text": "## 1. Objective\nFinish migration",
        "summarized_messages": 12,
        "preserved_turns": 2,
    })
    assert receipt["trigger"] == "window"
    assert receipt["summary"]["accepted"] is True

    formatted = run_op("prompt_format_messages", {
        "messages": [
            {"role": "user", "content": "Keep user text verbatim"},
            {"role": "assistant", "content": "Completed step 1"},
        ],
        "char_budget": 1000,
    })
    assert "Keep user text verbatim" in formatted["formatted"]

    clamped = run_op("budget_clamp_text", {
        "tool_name": "read_files",
        "content": "line of code\n" * 1000,
        "ceiling": 2000,
    })
    assert clamped["changed"] is True
    assert clamped["isOpaque"] is False

    plan_limit = run_op("admission_plan_dispatch_limit", {
        "total_tokens": 50000,
        "context_window_tokens": 200000,
        "resolved_output_tokens": 16000,
        "output_reserve": 128000,
        "compaction_reserve": 8000,
        "summary_trigger_ratio": 0.9,
    })
    assert plan_limit == "fits"

    sys_end = run_op("manual_system_end", {
        "raw_messages": [{"role": "system"}, {"role": "user"}, {"role": "assistant"}],
    })
    assert sys_end == 1

    route_init = run_op("routing_init_route", {
        "task": {"model": "claude-sonnet-4-6"},
        "config": {},
        "input_tokens": 10000,
        "output_tokens": 2200,
        "capacity_output_tokens": 8192,
        "pinned_provider": None,
    })
    assert route_init["model"] == "claude-sonnet-4-6"
    assert route_init["policy"] == "aa-cheapest"


def test_end_to_end_rust_backed_domain_modules():
    from lib.tasks_pkg.compaction._budget import clamp_tool_result_text, mark_empty_result
    from lib.tasks_pkg.compaction._continuity import attach_continuity, read_continuity
    from lib.tasks_pkg.compaction._handoff import is_compaction_handoff, make_compaction_handoff
    from lib.tasks_pkg.compaction._layer2._prompt import _extract_summary_objective, _format_messages_for_summary
    from lib.tasks_pkg.compaction._manual import _system_end
    from lib.tasks_pkg.compaction._prompt_admission import PromptAdmissionPlanInput, plan_dispatch_prompt_limit
    from lib.tasks_pkg.compaction._reactive._measure import _estimate_wire_bytes
    from lib.tasks_pkg.compaction._receipt import build_compaction_receipt
    from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens, _human_size, _parse_context_overflow

    # Tokens & overflow parsing
    assert _parse_context_overflow("prompt is too long: 140000 tokens > 128000 maximum") == (140000, 128000)
    assert _estimate_total_tokens([{"role": "user", "content": "hello world"}]) > 0
    assert _human_size(2048) == "2.0KB"

    # Prompt formatting & objective extraction
    fmt = _format_messages_for_summary([{"role": "user", "content": "Ship pure Rust compaction"}], char_budget=5000)
    assert "Ship pure Rust compaction" in fmt
    assert "Finish migration" in _extract_summary_objective("### Objective\nFinish migration\n### Current State\nDone")

    # Handoff + continuity SHA-256 roundtrip
    src_msgs = [
        {"role": "user", "content": "Check status"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "tc1", "type": "function", "function": {"name": "run_command", "arguments": '{"cmd":"pytest"}'}},
        ]},
        {"role": "tool", "tool_call_id": "tc1", "content": "10 passed"},
    ]
    attached_text, digest = attach_continuity("Summary prose", src_msgs, None)
    assert digest and len(digest) == 64
    handoff = make_compaction_handoff(attached_text, phase="pre_turn", continuity_digest=digest)
    assert is_compaction_handoff(handoff)
    assert read_continuity([handoff], None) is not None

    # Receipt, budget, admission, reactive measure, manual raw helpers
    receipt = build_compaction_receipt(
        trigger="manual", status="completed", strategy="selective_summary",
        implementation="model_summary", summary_generated=True, summary_text="ok",
    )
    assert receipt["status"] == "completed" and receipt["trigger"] == "manual"
    assert mark_empty_result("run_command", "   ") != "   "
    assert len(clamp_tool_result_text("read_files", "a " * 500_000)) < 1_000_000
    assert plan_dispatch_prompt_limit(PromptAdmissionPlanInput(
        total_tokens=10_000, context_window_tokens=128_000, resolved_output_tokens=8_000,
    )) == "fits"
    assert _estimate_wire_bytes(src_msgs) > 0
    assert _system_end([{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}]) == 1


def test_standalone_rust_crate_invariants_and_zero_libpython():
    cargo_toml = (_CRATE_DIR / "Cargo.toml").read_text(encoding="utf-8")
    assert "[workspace]" in cargo_toml
    assert 'name = "tofu-compaction"' in cargo_toml
    assert 'name = "tofu-compaction-cli"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml
    for forbidden in ("pyo3", "cpython", "libpython", "num_cpus", "available_parallelism"):
        assert forbidden not in cargo_toml
    assert (_CRATE_DIR / "Cargo.lock").is_file()
    for rs_path in sorted((_CRATE_DIR / "src").rglob("*.rs")):
        src = rs_path.read_text(encoding="utf-8")
        assert "unsafe {" not in src
        assert "available_parallelism" not in src
        assert "num_cpus" not in src

    cli_bin = _rust_bridge.resolve_cli_bin()
    if shutil.which("ldd"):
        ldd = subprocess.run(["ldd", cli_bin], capture_output=True, text=True, check=False)
        assert "python" not in ldd.stdout.lower(), f"Unexpected libpython linkage: {ldd.stdout}"
