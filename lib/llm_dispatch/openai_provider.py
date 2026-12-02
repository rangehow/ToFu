"""Canonicalize the official OpenAI provider onto the GPT-5.6 contract (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)


def is_official_openai_provider(provider: dict) -> bool:
    if not isinstance(provider, dict):
        return False
    return bool(_bridge.call('openai_is_official_provider', {'provider': provider}))


def normalize_official_openai_provider(provider: dict) -> dict:
    if not isinstance(provider, dict):
        return {}
    return dict(_bridge.call('openai_normalize_official_provider', {'provider': provider}))
