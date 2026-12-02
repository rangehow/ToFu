"""Lesson trigger backfill prompt, parser, and surgical frontmatter insertion (Rust-backed)."""

from __future__ import annotations

import re

from lib.memory import _rust_bridge as _rb

_FRONTMATTER_RE = re.compile(r'\A---\n(.*?)\n---', re.DOTALL)
TRIGGER_BACKFILL_SYSTEM: str = _rb.call('triggers', {'action': 'system_prompt'})


def trigger_backfill_input(lesson_markdown: str) -> str:
    return _rb.call('triggers', {'action': 'backfill_input', 'lesson_markdown': lesson_markdown})


def parse_trigger(text: str) -> str:
    return _rb.call('triggers', {'action': 'parse_trigger', 'text': text})


def has_trigger_line(lesson_markdown: str) -> bool:
    return bool(_rb.call('triggers', {'action': 'has_trigger_line', 'lesson_markdown': lesson_markdown}))


def with_trigger_line(lesson_markdown: str, trigger: str) -> str:
    return _rb.call('triggers', {
        'action': 'with_trigger_line',
        'lesson_markdown': lesson_markdown,
        'trigger': trigger,
    })


__all__ = [
    'TRIGGER_BACKFILL_SYSTEM', 'trigger_backfill_input', 'parse_trigger',
    'has_trigger_line', 'with_trigger_line',
]
