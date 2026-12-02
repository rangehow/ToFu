"""Vertical cutover verification for pure-Rust `packages/tofu-llm` and `lib/llm/`.

Proves:
  1. Single-path Rust execution across all 36 cut-over modules in `lib/llm/`.
  2. Persistent `tofu-llm-cli jsonl` daemon reuse across sequential RPC calls.
  3. Zero dual pure-Python fallback markers in `lib/llm/**` and zero new env knobs
     in `lib/llm/_rust_bridge.py`.
  4. Direct CLI subcommand execution (`tofu-llm-cli <op> --json ...`).
  5. Fail-closed `RuntimeError` when `tofu-llm-cli` is missing or non-executable.
  6. Standalone pure-Rust crate metadata (no `pyo3`/`libpython`, `#![forbid(unsafe_code)]`).
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import subprocess

import pytest

from lib.llm import _rust_bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_LIB_LLM_DIR = _REPO_ROOT / "lib" / "llm"
_CRATE_DIR = _REPO_ROOT / "packages" / "tofu-llm"

_CUTOVER_MODULES = (
    "lib/llm/llm_errors.py",
    "lib/llm/request_repair.py",
    "lib/llm/llm_json.py",
    "lib/llm/json_extract.py",
    "lib/llm/tool_call_ids.py",
    "lib/llm/body/_canonical_wire.py",
    "lib/llm/body/_model_tweaks.py",
    "lib/llm/body/_clamp.py",
    "lib/llm/cache_affinity.py",
    "lib/llm/cache_exchange.py",
    "lib/llm/route_features.py",
    "lib/llm/gateway_shape.py",
    "lib/llm/request_prefix.py",
    "lib/llm/terminal_tool_text.py",
    "lib/llm/request_receipt.py",
    "lib/llm/reasoning.py",
    "lib/llm/_reasoning_legacy.py",
    "lib/llm/conversion.py",
    "lib/llm/responses_replay.py",
    "lib/llm/responses_state_origin.py",
    "lib/llm/responses_outbound/_message_phase.py",
    "lib/llm/responses_outbound/_url.py",
    "lib/llm/anthropic_outbound/_url.py",
    "lib/llm/_sse_framer.py",
    "lib/llm/anthropic_outbound/_from_anthropic.py",
    "lib/llm/anthropic_outbound/_sse.py",
    "lib/llm/anthropic_outbound/_to_anthropic.py",
    "lib/llm/responses_outbound/_reasoning.py",
    "lib/llm/responses_outbound/_from_responses.py",
    "lib/llm/responses_outbound/_sse.py",
    "lib/llm/responses_outbound/_to_responses.py",
    "lib/llm/stream_result.py",
    "lib/llm/_sse_core.py",
    "lib/llm/cache.py",
    "lib/llm/diagnostic_timing.py",
    "lib/llm/tool_wire.py",
)

_FORBIDDEN_FALLBACK_PATTERNS = (
    re.compile(r"\b_USE_RUST\b"),
    re.compile(r"\bRUST_ENABLED\b"),
    re.compile(r"\bUSE_RUST_BRIDGE\b"),
    re.compile(r"\bfallback_python\b"),
    re.compile(r"\b_PYTHON_FALLBACK\b"),
    re.compile(r"\b_FALLBACK_TO_PYTHON\b"),
)


def test_cutover_modules_use_rust_bridge_with_zero_dual_fallback():
    for rel in _CUTOVER_MODULES:
        src = (_REPO_ROOT / rel).read_text(encoding="utf-8")
        assert "_rust_bridge" in src, f"{rel} does not route through lib.llm._rust_bridge"

    for py_path in sorted(_LIB_LLM_DIR.rglob("*.py")):
        src = py_path.read_text(encoding="utf-8")
        for pat in _FORBIDDEN_FALLBACK_PATTERNS:
            assert pat.search(src) is None, (
                f"Forbidden dual-fallback marker {pat.pattern!r} found in {py_path}"
            )


def test_rust_bridge_introduces_zero_new_env_knobs():
    src = (_LIB_LLM_DIR / "_rust_bridge.py").read_text(encoding="utf-8")
    assert "os.environ.get" not in src
    assert "os.getenv" not in src
    assert "TOFU_LLM_" not in src


def test_persistent_jsonl_daemon_reused_across_calls():
    info1 = _rust_bridge.call("version", {})
    assert info1["crate"] == "tofu-llm"
    assert info1["pure_rust"] is True
    gen1 = _rust_bridge.daemon_generation()
    assert gen1 >= 1

    info2 = _rust_bridge.call("version", {})
    assert info2 == info1
    assert _rust_bridge.daemon_generation() == gen1


def test_fail_closed_when_cli_binary_missing():
    missing = "/nonexistent/path/to/tofu-llm-cli-missing"
    try:
        _rust_bridge.set_cli_bin(missing)
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.resolve_cli_bin()
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.call("version", {})
    finally:
        _rust_bridge.set_cli_bin(None)

    # Normal resolution recovers cleanly after restoring default discovery.
    assert _rust_bridge.call("version", {})["pure_rust"] is True


def test_direct_cli_subcommands():
    cli_bin = _rust_bridge.resolve_cli_bin()

    ver_flag = subprocess.run(
        [cli_bin, "--version"], capture_output=True, text=True, check=True,
    )
    assert ver_flag.stdout.strip().startswith("tofu-llm-cli ")

    def run_op(op: str, payload: dict) -> object:
        proc = subprocess.run(
            [cli_bin, op, "--json", json.dumps(payload)],
            capture_output=True, text=True, check=True,
        )
        return json.loads(proc.stdout)

    assert run_op("version", {})["pure_rust"] is True

    classified = run_op("error_classify", {
        "status_code": 429,
        "err_msg": "Rate limit exceeded",
        "model": "gpt-5",
        "max_tokens": 4096,
        "credential_present": True,
        "now": 1000.0,
    })
    assert classified["exception_class"] == "RateLimitError"

    summary = run_op("error_summarize_body", {
        "text": '{"error": {"message": "bad request", "code": "invalid_param"}}',
    })
    assert "bad request" in summary

    repaired = run_op("error_repair_mojibake", {"text": "你好世界"})
    assert repaired == "你好世界"

    extracted = run_op("json_extract", {
        "text": 'Here you go:\n```json\n{"status": "ok", "count": 3}\n```',
    })
    assert extracted["found"] is True
    assert extracted["value"] == {"status": "ok", "count": 3}

    canon = run_op("wire_canonicalize_message", {
        "message": {"content": "hello", "role": "user"},
    })
    assert list(canon.keys()) == ["role", "content"]

    id_map = run_op("tool_call_ids_wire_map", {
        "messages": [
            {"role": "assistant", "tool_calls": [
                {"id": "bad/id:1", "type": "function", "function": {"name": "f", "arguments": "{}"}},
            ]},
            {"role": "tool", "tool_call_id": "bad/id:1", "content": "ok"},
        ],
        "spec": {
            "name": "anthropic",
            "max_length": 64,
            "invalid_char_pattern": "[^a-zA-Z0-9_-]",
            "prefix": "toolu_",
        },
    })
    assert "bad/id:1" in id_map
    assert re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", id_map["bad/id:1"])

    anth = run_op("anthropic_response_to_openai", {
        "data": {
            "id": "msg_1",
            "model": "claude-sonnet-4-6",
            "content": [{"type": "text", "text": "hello"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 2},
        },
    })
    assert anth["choices"][0]["message"]["content"] == "hello"
    assert anth["choices"][0]["finish_reason"] == "stop"

    resp = run_op("responses_response_to_openai", {
        "data": {
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "world"}],
            }],
            "usage": {"input_tokens": 5, "output_tokens": 3},
        },
        "tool_name_reverse": {},
    })
    assert resp["choices"][0]["message"]["content"] == "world"
    assert resp["choices"][0]["finish_reason"] == "stop"


def test_end_to_end_rust_backed_domain_modules():
    from lib.llm._sse_core import SSEAccumulator, _foreign_chat_payload_protocol
    from lib.llm._sse_framer import SSEFramer
    from lib.llm.anthropic_outbound import (
        AnthropicSSETranslator, anthropic_response_to_openai, openai_body_to_anthropic,
    )
    from lib.llm.body._canonical_wire import canonicalize_message_order
    from lib.llm.cache import add_cache_breakpoints
    from lib.llm.diagnostic_timing import DiagnosticTiming, bind_timing, timing_stage
    from lib.llm.json_extract import extract_first_json_object
    from lib.llm.llm_errors import RateLimitError, _classify_http_error
    from lib.llm.responses_outbound import (
        ResponsesSSETranslator, openai_body_to_responses, responses_response_to_openai,
    )
    from lib.llm.stream_result import is_gateway_limit_response
    from lib.llm.tool_wire import fit_tool_name_budget, tool_name_bytes

    # 1. Error classification
    with pytest.raises(RateLimitError):
        _classify_http_error(429, "rate limit exceeded", model="gpt-5", log_prefix="[test]")

    # 2. JSON extraction
    assert extract_first_json_object('```json\n{"a": 1}\n```') == {"a": 1}

    # 3. Canonical wire order
    assert list(canonicalize_message_order({"content": "hi", "role": "user"}).keys()) == [
        "role", "content",
    ]

    # 4. Cache breakpoint annotation
    body = {
        "model": "claude-sonnet-4-6",
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hello"},
        ],
    }
    add_cache_breakpoints(body, api_protocol="anthropic")
    assert body["messages"][0]["content"][0]["cache_control"] == {"type": "ephemeral"}
    assert body["messages"][1]["content"][0]["cache_control"] == {"type": "ephemeral"}

    # 5. Anthropic outbound + inbound + SSE translation
    anth_req = openai_body_to_anthropic(body)
    assert anth_req["model"] == "claude-sonnet-4-6"
    assert anth_req["messages"][0]["role"] == "user"
    anth_tr = AnthropicSSETranslator()
    chunks = anth_tr.translate(json.dumps({
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "text_delta", "text": "ok"},
    }))
    assert chunks and chunks[0]["choices"][0]["delta"]["content"] == "ok"
    assert anthropic_response_to_openai({
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
    })["choices"][0]["message"]["content"] == "ok"

    # 6. Responses outbound + inbound + SSE translation
    resp_req, rev = openai_body_to_responses({
        "model": "gpt-5", "messages": [{"role": "user", "content": "ping"}],
    })
    assert resp_req["input"][0]["role"] == "user"
    assert rev == {}
    resp_tr = ResponsesSSETranslator()
    rchunks = resp_tr.translate(json.dumps({
        "type": "response.output_text.delta", "delta": "pong",
    }))
    assert rchunks and rchunks[0]["choices"][0]["delta"]["content"] == "pong"
    assert responses_response_to_openai({
        "status": "completed",
        "output": [{"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "pong"}]}],
    })["choices"][0]["message"]["content"] == "pong"

    # 7. SSE framer + SSEAccumulator + stream_result
    from lib.llm.diagnostics import RawSSEDumper
    framer = SSEFramer()
    acc = SSEAccumulator(
        {"model": "gpt-5"}, "cutover-1", RawSSEDumper("gpt-5", "cutover-1", {}), None, 0.0,
    )
    for ev in framer.feed(
        b'data: {"choices":[{"delta":{"content":"hello"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'
    ):
        acc.feed_event(ev)
    res = acc.finalize()
    assert res.message["content"] == "hello"
    assert _foreign_chat_payload_protocol({"type": "message_start"}) == "anthropic"
    assert is_gateway_limit_response("429 Too Many Requests", "stop", 0)

    # 8. Diagnostic timing
    now = [0.0]
    timing = DiagnosticTiming(kind="cutover", clock=lambda: now[0], emit=lambda _r: None)
    with bind_timing(timing):
        with timing_stage("provider_call"):
            now[0] = 0.25
    timing.complete()
    assert timing.snapshot()["stages"]["provider_call"]["total_ms"] == 250.0

    # 9. Tool wire name budget
    tools = [
        {"type": "function", "function": {"name": "a"}},
        {"type": "function", "function": {"name": "very_long_optional_tool_name"}},
    ]
    assert tool_name_bytes(tools) == 2 + 29
    kept = fit_tool_name_budget(tools, budget_bytes=10, required_names={"a"})
    assert [t["function"]["name"] for t in kept] == ["a"]


def test_standalone_rust_crate_invariants():
    cargo_toml = (_CRATE_DIR / "Cargo.toml").read_text(encoding="utf-8")
    assert "[workspace]" in cargo_toml
    assert 'name = "tofu-llm"' in cargo_toml
    assert 'name = "tofu-llm-cli"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml
    for forbidden in ("pyo3", "cpython", "libpython", "num_cpus", "available_parallelism"):
        assert forbidden not in cargo_toml
    assert (_CRATE_DIR / "Cargo.lock").is_file()
    for rs_path in sorted((_CRATE_DIR / "src").rglob("*.rs")):
        src = rs_path.read_text(encoding="utf-8")
        assert "unsafe {" not in src
        assert "available_parallelism" not in src
        assert "num_cpus" not in src
