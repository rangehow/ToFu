"""Orchestration flow token parsing (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration.chat_flow_selection import CHAT_FLOW_BUILTINS
from lib.server_boot._tail_bridge import call as _tail_call


def _parse_active_flow(value: Any) -> tuple[str, str]:
    res = _tail_call(
        'conv_config.parse_active_flow',
        {'value': value, 'builtins': sorted(CHAT_FLOW_BUILTINS)},
        sanitize=True,
        strict=False,
    )
    return str(res[0]), str(res[1])
