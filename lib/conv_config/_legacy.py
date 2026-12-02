"""Legacy preset -> canonical model_id migration (Rust-backed)."""

from __future__ import annotations

from typing import Any, Optional

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

# Kept exported for frontend parity checks (frontend/src/runtime/sections/core/cost.js).
_LEGACY_PRESET_TO_MODEL: dict[str, str] = {
    'qwen': 'qwen3.6-plus',
    'low': 'qwen3.6-plus',
    'gemini': 'gemini-3-flash-preview',
    'gemini_flash': 'gemini-3-flash-preview',
    'minimax': 'MiniMax-M2.7',
    'doubao': 'Doubao-Seed-2.0-pro',
    'opus': 'aws.claude-opus-4.7',
    'gpt-5.6-pro': 'gpt-5.6',
    'medium': 'aws.claude-opus-4.7',
    'high': 'aws.claude-opus-4.7',
    'xhigh': 'aws.claude-opus-4.7',
    'max': 'aws.claude-opus-4.7',
}

_LEGACY_PRESET_TO_DEPTH: dict[str, str] = {
    'medium': 'medium',
    'high': 'high',
    'xhigh': 'xhigh',
    'max': 'max',
}


def canonicalise_model_id(value: Any) -> str:
    return str(_tail_call('conv_config.canonicalise_model_id', {'value': value}, sanitize=True, strict=False))


def extract_legacy_thinking_depth(value: Any) -> Optional[str]:
    return _tail_call('conv_config.extract_legacy_thinking_depth', {'value': value}, sanitize=True, strict=False)
