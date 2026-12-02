"""Per-model backend resolution backed by pure Rust."""

from __future__ import annotations

import threading

from lib.log import get_logger
from lib.tool_results import _rust_bridge

from .anthropic_api import AnthropicAPICounter
from .base import TokenCounter
from .deepseek_counter import DeepSeekCounter
from .gemini_api import GeminiAPICounter
from .heuristic import HeuristicCounter
from .hf_counter import HuggingFaceCounter
from .tiktoken_counter import TiktokenCounter

logger = get_logger(__name__)

_lock = threading.Lock()
_singletons: dict[str, TokenCounter] = {}
_BACKEND_CLASSES = {
    'anthropic_api': AnthropicAPICounter,
    'gemini_api': GeminiAPICounter,
    'deepseek': DeepSeekCounter,
    'hf': HuggingFaceCounter,
    'tiktoken': TiktokenCounter,
    'heuristic': HeuristicCounter,
}


def _get(name: str, cls):
    with _lock:
        inst = _singletons.get(name)
        if inst is None:
            inst = cls()
            _singletons[name] = inst
        return inst


def _by_name(name: str) -> TokenCounter:
    return _get(name, _BACKEND_CLASSES[name])


def _model_family(model: str) -> str:
    return str(_rust_bridge.call('tc_model_family', {'model': model or ''}))


def resolve(model: str) -> list[TokenCounter]:
    """Return the ordered counter list for ``model``."""
    names = _rust_bridge.call('tc_resolve_backends', {'model': model or ''})
    return [_by_name(name) for name in names]


def force_backend(name: str) -> list[TokenCounter]:
    """Return a single-element list for forced-mode overrides."""
    res = _rust_bridge.call('tc_force_backend', {'name': name or ''})
    if res.get('unknown'):
        logger.warning('[TokenCounter] Unknown forced backend %r, using auto', name)
    return [_by_name(item) for item in res['backends']]


__all__ = ['resolve', 'force_backend']
