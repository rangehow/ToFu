"""lib/memory/relevance/_tokenize.py — single-path Rust CJK/Latin tokenizer."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import MEMORY_SEARCH_BODY_MAX_CHARS

logger = get_logger(__name__)

try:
    import tofu_memory as _native
except ImportError:
    _native = None

DEFAULT_TOP_K = 30
BM25_K1 = 1.5
BM25_B = 0.75


def _utf8_safe(text: str) -> str:
    try:
        text.encode('utf-8')
        return text
    except UnicodeEncodeError:
        return text.encode('utf-8', 'replace').decode('utf-8')


def _memory_payload(mem: dict[str, Any], include_body: bool = False) -> dict[str, Any]:
    if not isinstance(mem, dict):
        raise TypeError('memory must be a dict')
    payload: dict[str, Any] = {}
    for key in ('name', 'description', 'trigger', 'tags'):
        if key in mem:
            payload[key] = mem[key]
    if include_body and 'body' in mem:
        payload['body'] = mem['body']
    return payload


def _cjk_tokens(text: str) -> list[str]:
    """Rust CJK bigram tokenizer (PyO3 fast path or `tofu-memory-cli`)."""
    if not isinstance(text, str):
        raise TypeError('text must be a string')
    safe = _utf8_safe(text)
    if _native is not None:
        return _native.cjk_tokens(safe)
    return _rb.call('tokenize', {'action': 'cjk_tokens', 'text': safe})


def _tokenize(text: str) -> list[str]:
    """Rust Latin + CJK bigram tokenizer (PyO3 fast path or `tofu-memory-cli`)."""
    if not isinstance(text, str):
        raise TypeError('text must be a string')
    safe = _utf8_safe(text)
    if _native is not None:
        return _native.tokenize(safe)
    return _rb.call('tokenize', {'action': 'tokenize', 'text': safe})


def _memory_document_text(mem: dict[str, Any], include_body: bool = False) -> str:
    """Return the exact document text ranked by Rust BM25."""
    return _rb.call('tokenize', {
        'action': 'memory_document_text',
        'memory': _memory_payload(mem, include_body=include_body),
        'include_body': bool(include_body),
        'body_max_chars': MEMORY_SEARCH_BODY_MAX_CHARS,
    })


def _build_memory_doc(mem: dict[str, Any], include_body: bool = False) -> list[str]:
    """Build a token list from a memory's metadata (and optional bounded body)."""
    return _rb.call('tokenize', {
        'action': 'build_memory_doc',
        'memory': _memory_payload(mem, include_body=include_body),
        'include_body': bool(include_body),
        'body_max_chars': MEMORY_SEARCH_BODY_MAX_CHARS,
    })
