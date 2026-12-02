"""lib/llm_dispatch/config/_aliases.py — Model alias groups & lookup map (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

MODEL_ALIAS_GROUPS: list[set[str]] = [
    set(group) for group in _bridge.call('config_model_alias_groups')
]

MODEL_ALIASES: dict[str, set[str]] = {}
for _group in MODEL_ALIAS_GROUPS:
    for _m in _group:
        MODEL_ALIASES[_m] = _group
