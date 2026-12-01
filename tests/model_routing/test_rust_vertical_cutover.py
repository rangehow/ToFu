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
