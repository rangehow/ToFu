"""Context section identity and Turn text memo backed by `tofu-core-utils`."""
from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from typing import NamedTuple

from lib.error_envelope._rust_bridge import call as _rust_call


class ContextSection(NamedTuple):
    """One observed marker span; identification alone grants no authority."""

    id: str
    content_hash: str
    part: int
    start: int
    end: int


_MISSING = object()


class TextMemo:
    """Pure results of immutable texts, kept for the current and previous round."""

    __slots__ = ('current', 'previous')

    def __init__(self):
        self.current: dict = {}
        self.previous: dict = {}

    def get(self, key, compute):
        value = self.current.get(key, _MISSING)
        if value is _MISSING:
            value = self.previous.get(key, _MISSING)
            if value is _MISSING:
                value = compute()
            self.current[key] = value
        return value

    def next_round(self) -> None:
        self.previous, self.current = self.current, {}


_TEXT_MEMO: ContextVar[TextMemo | None] = ContextVar('context_sections_text_memo', default=None)


@contextmanager
def text_memo_scope():
    """Memoize text-pure section reads for the enclosed invocation."""
    token = _TEXT_MEMO.set(TextMemo())
    try:
        yield
    finally:
        _TEXT_MEMO.reset(token)


def next_text_memo_round() -> None:
    """Round boundary of the active scope; texts unused for a round are dropped."""
    memo = _TEXT_MEMO.get()
    if memo is not None:
        memo.next_round()


def memoized_text(key: tuple, compute):
    """``compute()``, a pure function of the ``str`` values in ``key``."""
    memo = _TEXT_MEMO.get()
    return compute() if memo is None else memo.get(key, compute)


def _canonical_section(block_id: str, body: str) -> str:
    return _rust_call('ls_canonical_section', {'block_id': block_id, 'body': body})


def block_content_hash(block_id: str, text: str) -> str:
    return _rust_call('ls_block_content_hash', {'block_id': block_id, 'text': text})


def _strip_to_body(span: str) -> str:
    return _rust_call('ls_strip_to_body', {'span': span})


def _scan_sections(text: str) -> tuple:
    return tuple(tuple(row) for row in _rust_call('ls_scan_sections', {'text': text}))


def text_sections(text: str) -> tuple:
    return memoized_text(('sections', text), lambda: _scan_sections(text))


def context_sections(content):
    parts = content if isinstance(content, list) else [content]
    for index, part in enumerate(parts):
        text = part.get('text') if isinstance(part, dict) else part
        if not isinstance(text, str):
            continue
        for _raw_id, block_id, digest, start, end in text_sections(text):
            yield ContextSection(block_id, digest, index, start, end)


def remove_managed_section(message: dict, block_id: str) -> dict | None:
    return _rust_call('ls_remove_managed_section', {
        'message': message, 'block_id': block_id,
    })
