"""Public conversation-settings policy, shared by ingress and projections.

Routed directly to the pure-Rust `tofu-conversation-sync` engine.
"""

from __future__ import annotations

from collections.abc import Mapping
import json
from pathlib import Path
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.execution_identity import RESERVED_EXECUTION_FIELDS

CONVERSATION_SETTINGS_CONTRACT = json.loads(
    (Path(__file__).resolve().parents[2] / "contracts"
     / "conversation_settings_v1.json").read_text(encoding="utf-8")
)
CATALOG_SETTING_KEYS = frozenset(
    key for key, spec in CONVERSATION_SETTINGS_CONTRACT["keys"].items()
    if spec.get("catalog")
)
MCP_WIRE_DECLARATIONS_SETTING_KEY = "_mcpWireDeclarations"
TOOL_WIRE_BASELINE_SETTING_KEY = "_toolWireBaseline"
PRIVATE_CONVERSATION_SETTING_KEYS = (
    frozenset({
        MCP_WIRE_DECLARATIONS_SETTING_KEY,
        TOOL_WIRE_BASELINE_SETTING_KEY,
        "_portableImport",
    })
    | RESERVED_EXECUTION_FIELDS
)
_PRIVATE_KEYS_SORTED = sorted(PRIVATE_CONVERSATION_SETTING_KEYS)


def public_conversation_settings(settings: Mapping[str, Any]) -> dict[str, Any]:
    """Copy public keys without inspecting (possibly malformed) private values."""
    if _rb.native_ext is not None:
        return dict(_rb.native_ext.public_conversation_settings(
            dict(settings), _PRIVATE_KEYS_SORTED
        ))
    return _rb.filter_mapping_keys(
        settings,
        op="settings_policy",
        action="public_conversation_settings",
        payload_key="settings",
        excluded_key="private_keys",
        excluded=_PRIVATE_KEYS_SORTED,
    )


def public_conversation_defaults(
    defaults: Mapping[str, Any] | None,
) -> dict[str, Any]:
    """Sanitize settings carried by create/append/queued turn defaults."""
    result = dict(defaults or {})
    if isinstance(result.get("settings"), Mapping):
        result["settings"] = public_conversation_settings(result["settings"])
    return result
