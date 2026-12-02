"""lib/llm_dispatch/discovery/_thinking.py — Thinking-format detection (Rust-backed)."""

from __future__ import annotations

import re

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

# Exported for regression inspection (tests/pricing/test_deepseek_retirement_peak.py);
# runtime detection executes in Rust (`discovery_detect_thinking_format`).
_THINKING_FORMAT_HINTS = [
    (re.compile(r'claude|anthropic|fable', re.I), 'thinking_type'),
    (re.compile(r'doubao|seed.*pro', re.I), 'thinking_type'),
    (re.compile(r'qwen|qwq', re.I), 'enable_thinking'),
    (re.compile(r'gemini', re.I), 'reasoning_effort'),
    (re.compile(r'grok', re.I), 'reasoning_effort'),
    (re.compile(r'longcat', re.I), 'enable_thinking'),
    (re.compile(r'glm', re.I), 'thinking_type'),
    (re.compile(r'deepseek-(?:v[4-9]|flash)', re.I), 'thinking_type'),
]

_CHAT_TEMPLATE_KWARGS_ENGINES = frozenset({'sglang', 'vllm'})


def _is_chat_template_kwargs_engine(models: list[dict]) -> bool:
    """True iff /v1/models advertises a self-hosted chat_template_kwargs shim."""
    return bool(_bridge.call('discovery_is_chat_template_kwargs_engine', {
        'models': list(models or ()),
    }))


def _detect_thinking_format(models: list[dict], brand: str) -> str:
    """Suggest the thinking_format for a provider based on its models and brand."""
    return str(_bridge.call('discovery_detect_thinking_format', {
        'models': list(models or ()),
        'brand': str(brand or ''),
    }))
