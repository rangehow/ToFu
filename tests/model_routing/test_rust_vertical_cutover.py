"""Vertical cutover invariants for single-path pure-Rust `lib/model_routing/`."""
from __future__ import annotations

from pathlib import Path
import re

import pytest

from lib.model_routing import _rust_bridge
from lib.model_routing.domain import ModelRoutingError, normalize_document

pytestmark = pytest.mark.unit

_LIB_DIR = Path(__file__).resolve().parents[2] / "lib" / "model_routing"


def test_zero_dual_python_fallbacks_remain_in_lib_model_routing():
    forbidden = re.compile(
        r"\bimport\s+tofu_model_routing\b"
        r"|\bimport\s+tofu_llm_dispatch\b"
        r"|\bdef\s+_python_[a-zA-Z0-9_]+\b"
    )
    offenders: dict[str, list[str]] = {}
    for py_file in sorted(_LIB_DIR.glob("*.py")):
        matches = forbidden.findall(py_file.read_text(encoding="utf-8"))
        if matches:
            offenders[py_file.name] = matches
    assert offenders == {}


def test_rust_bridge_version_and_persistent_daemon_generation():
    info = _rust_bridge.call("version")
    assert info["crate"] == "tofu-model-routing"
    gen = _rust_bridge.daemon_generation()
    assert gen >= 1
    assert _rust_bridge.call("canonical_display_name", {"value": "glm-5.3-flash"}) == "GLM 5.3 Flash"
    assert _rust_bridge.daemon_generation() == gen


def test_rust_bridge_fails_closed_when_explicit_binary_is_missing(tmp_path):
    missing = tmp_path / "does-not-exist-cli"
    _rust_bridge.set_cli_bin(missing)
    try:
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.call("version")
    finally:
        _rust_bridge.set_cli_bin(None)
    # Recovers cleanly once override is cleared.
    assert _rust_bridge.call("version")["crate"] == "tofu-model-routing"


def test_rust_bridge_reconstructs_typed_model_routing_errors():
    with pytest.raises(ModelRoutingError) as exc_info:
        normalize_document({"contract_version": "tofu.model-routing/v1"})
    assert exc_info.value.field == "contract_version"
    assert exc_info.value.kind == "model_routing_invalid"


def test_rust_bridge_does_not_hold_lock_during_json_serialization_or_loads(monkeypatch):
    seen_lock_states: dict[str, bool] = {}
    orig_dumps = _rust_bridge._dumps_request
    orig_loads = _rust_bridge.json.loads

    def wrapped_dumps(*args, **kwargs):
        seen_lock_states["dumps"] = _rust_bridge._lock.locked()
        return orig_dumps(*args, **kwargs)

    def wrapped_loads(*args, **kwargs):
        seen_lock_states["loads"] = _rust_bridge._lock.locked()
        return orig_loads(*args, **kwargs)

    monkeypatch.setattr(_rust_bridge, "_dumps_request", wrapped_dumps)
    monkeypatch.setattr(_rust_bridge.json, "loads", wrapped_loads)
    info = _rust_bridge.call("version")
    assert info["crate"] == "tofu-model-routing"
    assert seen_lock_states == {"dumps": False, "loads": False}


def test_rust_bridge_reset_after_fork_and_lock_free_queue_drop():
    import os

    assert _rust_bridge.call("version")["crate"] == "tofu-model-routing"
    assert _rust_bridge._daemon_pid == os.getpid()
    # queue_drop must remain lock-free even when _lock is held
    with _rust_bridge._lock:
        _rust_bridge.queue_drop("compiler_drop", 999_999, 0)
    assert _rust_bridge._pending_drops

    old_proc = _rust_bridge._daemon_proc
    _rust_bridge._reset_after_fork()
    try:
        assert _rust_bridge._daemon_proc is None
        assert _rust_bridge._daemon_bin == ""
        assert _rust_bridge._daemon_pid == 0
        assert _rust_bridge._pending_drops == []
        assert _rust_bridge.call("version")["crate"] == "tofu-model-routing"
        assert _rust_bridge._daemon_pid == os.getpid()
    finally:
        if old_proc is not None and old_proc.poll() is None:
            try:
                if old_proc.stdin:
                    old_proc.stdin.close()
                old_proc.wait(timeout=3)
            except Exception:
                old_proc.kill()
