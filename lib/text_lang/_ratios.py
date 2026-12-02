"""lib/text_lang/_ratios.py — character-ratio heuristics via Rust media_lang."""

from __future__ import annotations

import re
from typing import NamedTuple

from lib.text_lang._rust_bridge import call as _tail_call

_CJK_RE = re.compile(r'[\u4e00-\u9fff\u3400-\u4dbf]')
_LATIN_RE = re.compile(r'[A-Za-z\u00c0-\u024f]')
_WHITESPACE_RE = re.compile(r'\s+')

CHINESE_RATIO_THRESHOLD = 0.30
ENGLISH_RATIO_THRESHOLD = 0.55
MIN_CHARS_FOR_DETECTION = 8
STALE_TRANSLATION_FRAC = 0.15
STALE_TRANSLATION_MIN_SOURCE_CHARS = 500


class DetectionResult(NamedTuple):
    code: str
    confidence: float
    source: str


def cjk_ratio(text: str) -> float:
    return float(_tail_call('text_lang.cjk_ratio', {'text': text if isinstance(text, str) else None}))


def is_predominantly_chinese(text: str) -> bool:
    return bool(_tail_call('text_lang.is_predominantly_chinese', {'text': text if isinstance(text, str) else None}))


def is_predominantly_english(text: str) -> bool:
    return bool(_tail_call('text_lang.is_predominantly_english', {'text': text if isinstance(text, str) else None}))


def is_stale_partial_translation(source: str, translated: str) -> bool:
    return bool(_tail_call('text_lang.is_stale_partial_translation', {
        'source': source if isinstance(source, str) else None,
        'translated': translated if isinstance(translated, str) else None,
    }))


def latin_ratio(text: str) -> float:
    return float(_tail_call('text_lang.latin_ratio', {'text': text if isinstance(text, str) else None}))


def guess_language(text: str) -> str:
    return str(_tail_call('text_lang.guess_language', {'text': text if isinstance(text, str) else None}))
