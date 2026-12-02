"""Closed consumption snapshot codec shared by execution and Flow recovery (Rust-backed)."""

from typing import Any

from lib.agent_core import _rust_bridge

FORMAT = 'tofu.execution-budget-snapshot/v1'
COUNTERS = ('tokens', 'root_tokens', 'tool_calls', 'model_ordinal', 'tool_ordinal')


def validate_snapshot(value: Any) -> dict[str, Any]:
    return _rust_bridge.call('frontier_validate_snapshot', {'value': value})
