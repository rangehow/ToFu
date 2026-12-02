"""Conservative identity policy for automatic translation."""

from __future__ import annotations

import re

from lib.knowledge import _rust_bridge

_HAS_LETTER_RE = re.compile(r"[^\W\d_]", re.UNICODE)


def identity_invariant_reason(text: str, target: str) -> tuple[bool, str]:
    if not text:
        return False, ""
    res = _rust_bridge.call('translate_identity_invariant_reason', {'text': text, 'target': target or ''})
    return bool(res['invariant']), str(res['reason'])


def should_skip_automatic_translation(text: str, target: str, target_code: str) -> bool:
    decision = _rust_bridge.call('translate_skip_policy_check', {'text': text, 'target': target or ''})['decision']
    if decision != 'need_detect':
        return decision == 'skip'
    from lib.text_lang import detect_language
    detected = detect_language(text, force_fasttext=True).code
    return not detected or detected == "unknown" or detected == target_code


__all__ = ["identity_invariant_reason", "should_skip_automatic_translation"]
