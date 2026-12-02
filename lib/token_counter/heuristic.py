"""Tier 0 heuristic: CJK-aware entropy estimator backed by pure Rust."""

from __future__ import annotations

from typing import Any, Optional

from lib.log import get_logger
from lib.tool_results import _rust_bridge

from .base import (
    TokenCounter,
    count_images,
    iter_message_texts,
    _IMAGE_TOKENS_DEFAULT,
    _STRUCTURAL_OVERHEAD_TOKENS,
)

logger = get_logger(__name__)

_CJK_LO = '\u3000'
_CJK_HI = '\uffef'
_DENSE_MIN_DISTINCT = 16


def cheap_estimate_text(text: str) -> int:
    """CJK-aware entropy estimate for a single text blob."""
    if not text:
        return 0
    return int(
        _rust_bridge.call('tc_cheap_estimate_text', {'text': text}, sanitize=True)
    )


def cheap_estimate(messages: list, system: Any = None, tools: Any = None, *,
                   estimate_text=cheap_estimate_text) -> int:
    """Cheap estimate for a full request."""
    if estimate_text is cheap_estimate_text:
        return int(
            _rust_bridge.call(
                'tc_cheap_estimate',
                {
                    'messages': list(messages or ()),
                    'system': system,
                    'tools': tools,
                },
                sanitize=True,
            )
        )
    text_tokens = sum(
        estimate_text(t)
        for t in iter_message_texts(messages, system, tools)
    )
    return text_tokens + count_images(messages) * _IMAGE_TOKENS_DEFAULT + _STRUCTURAL_OVERHEAD_TOKENS


class HeuristicCounter(TokenCounter):
    """Final-fallback backend — always returns a number."""

    name = 'heuristic'
    confidence = 'approx'
    needs_network = False

    def supports(self, model: str) -> bool:
        return True

    def count(self, messages: list, *, model: str,
              system: Any = None, tools: Any = None,
              **kwargs) -> Optional[int]:
        precomputed = kwargs.get('cheap_estimate_tokens')
        if isinstance(precomputed, int) and precomputed >= 0:
            return precomputed
        from .tiktoken_counter import request_text_count_view
        view = request_text_count_view(kwargs.get('text_count_memo'))
        if view is not None:
            return view.cheap_estimate(messages, system, tools)
        return cheap_estimate(messages, system=system, tools=tools)


__all__ = ['HeuristicCounter', 'cheap_estimate', 'cheap_estimate_text']
