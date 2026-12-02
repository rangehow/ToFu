"""lib/text_lang/_policy.py — cascade thresholds and frontend policy blobs."""

from __future__ import annotations

from lib.text_lang._fasttext import _fasttext_available
from lib.text_lang._rust_bridge import call as _tail_call

LANG_CONFIDENCE_THRESHOLD = 0.70
LANG_HIGH_CONFIDENCE = 0.90
LANG_SHORT_TEXT_CHARS = 20
LANG_THIN_LATIN_MARGIN = 0.15


def detect_language_policy() -> dict:
    return _tail_call('text_lang.detect_language_policy', {
        'fasttext_available': _fasttext_available(),
    })


def stale_translation_policy() -> dict:
    return _tail_call('text_lang.stale_translation_policy', {})
