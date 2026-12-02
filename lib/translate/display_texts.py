"""Translate short, mutually independent display strings in one bounded pass."""

from __future__ import annotations

from collections.abc import Callable, Iterable

from lib.knowledge import _rust_bridge

_SOURCE = 'English'


def translate_display_texts(
    texts: Iterable[str], target: str, *, log_tag: str, abort_check: Callable[[], bool] | None = None,
) -> dict[str, str]:
    from lib.conv_config import target_lang_code
    from .policy import translation_max_429_attempts
    from .prompt import _build_translate_prompt
    from .runtime._segments import _translate_segments_to_map
    from .skip_policy import should_skip_automatic_translation

    target_code = target_lang_code(target)
    result: dict[str, str] = {}
    pending: list[str] = []
    for text in _rust_bridge.call('translate_display_texts_dedup', {'texts': list(texts)}):
        if should_skip_automatic_translation(text, target, target_code):
            result[text] = text
        else:
            pending.append(text)
    if not pending:
        return result
    plan = _rust_bridge.call('translate_display_texts_build_plan', {'pending': pending})
    translated = _translate_segments_to_map(
        plan['segments'], _build_translate_prompt(target, _SOURCE), _SOURCE, target,
        log_tag=log_tag, abort_check=abort_check, overall_deadline=plan['overall_deadline'],
        max_429_attempts=translation_max_429_attempts(), defer_on_shared_contention=True,
    )
    return _rust_bridge.call('translate_display_texts_assemble', {'result': result, 'segments': plan['segments'], 'translated': translated})


__all__ = ['translate_display_texts']
