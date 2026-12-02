"""Base types and shared helpers for the token-counter package."""

from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass
import json as _json
from typing import Any, Optional

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

_IMAGE_TOKENS_DEFAULT = 800
_STRUCTURAL_OVERHEAD_TOKENS = 400
PER_MESSAGE_TOKENS = 4
REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY = '_reusableTextTokenCountsByIdentity'
REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_MAX = 4_096


@dataclass
class CountResult:
    tokens: int
    method: str
    elapsed_ms: int
    confidence: str = 'good'

    def as_dict(self) -> dict:
        return {
            'tokens': self.tokens,
            'method': self.method,
            'elapsed_ms': self.elapsed_ms,
            'confidence': self.confidence,
        }


class TokenCounter(ABC):
    name: str = 'base'
    confidence: str = 'good'
    needs_network: bool = False

    @abstractmethod
    def supports(self, model: str) -> bool:  # pragma: no cover
        ...

    @abstractmethod
    def count(self, messages: list, *, model: str, system: Any = None,
              tools: Any = None, **kwargs) -> Optional[int]:  # pragma: no cover
        ...


def iter_message_texts(messages: list, system: Any = None, tools: Any = None):
    """Yield every text blob in wire order, preserving Python `str` identities."""
    if system:
        if isinstance(system, str):
            yield system
        elif isinstance(system, list):
            for blk in system:
                if isinstance(blk, dict) and isinstance(blk.get('text'), str):
                    yield blk['text']
    if tools:
        try:
            yield _json.dumps(tools, ensure_ascii=False)
        except (TypeError, ValueError) as e:
            logger.debug('[TokenCounter] tool schema json.dumps failed: %s', e)
    for msg in messages or ():
        content = msg.get('content')
        if isinstance(content, str):
            yield content
        elif isinstance(content, list):
            for blk in content:
                if not isinstance(blk, dict):
                    continue
                btype = blk.get('type')
                if btype in ('text', 'input_text', 'output_text'):
                    txt = blk.get('text') or ''
                    if isinstance(txt, str):
                        yield txt
                elif btype == 'tool_result':
                    sub = blk.get('content')
                    if isinstance(sub, str):
                        yield sub
                    elif isinstance(sub, list):
                        for sb in sub:
                            if isinstance(sb, dict) and isinstance(sb.get('text'), str):
                                yield sb['text']
        r = msg.get('reasoning_content')
        if isinstance(r, str):
            yield r
        elif isinstance(r, list):
            for blk in r:
                if isinstance(blk, dict) and isinstance(blk.get('text'), str):
                    yield blk['text']
        for tc in msg.get('tool_calls') or ():
            fn = tc.get('function') or {}
            args = fn.get('arguments')
            if isinstance(args, str):
                yield args
            name = fn.get('name')
            if isinstance(name, str):
                yield name


def replays_opaque_reasoning(message: Any) -> bool:
    """Whether a message carries reasoning the provider counts but no text shows."""
    return bool(
        _rust_bridge.call(
            'tc_replays_opaque_reasoning', {'message': message}, sanitize=True
        )
    )


def count_images(messages: list) -> int:
    """Count ``image_url`` blocks across messages (fixed per-image fee)."""
    if not messages:
        return 0
    return int(
        _rust_bridge.call(
            'tc_count_images', {'messages': list(messages)}, sanitize=True
        )
    )


__all__ = [
    'CountResult', 'TokenCounter',
    'iter_message_texts', 'count_images', 'replays_opaque_reasoning',
    'PER_MESSAGE_TOKENS',
    '_IMAGE_TOKENS_DEFAULT', '_STRUCTURAL_OVERHEAD_TOKENS',
    'REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY',
    'REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_MAX',
]
