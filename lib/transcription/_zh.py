"""lib/transcription/_zh.py — fail-safe Chinese variant normalization."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def zh_variant_target() -> str | None:
    res = _tail_call('transcription.zh_variant_target', {
        'raw': os.environ.get('TOFU_ASR_ZH_VARIANT'),
    })
    if res.get('warn'):
        logger.warning('[STT] %s', res['warn'])
    return res.get('target')


def _has_cjk(text: str) -> bool:
    return bool(_tail_call('transcription.has_cjk', {'text': text or ''}))


def normalize_zh_variant(text: str) -> str:
    if not text:
        return text
    target = zh_variant_target()
    if not target or not _has_cjk(text):
        return text
    try:
        import zhconv
    except ImportError as e:
        logger.debug('[STT] zhconv not installed — skipping variant normalization: %s', e)
        return text
    try:
        converted = zhconv.convert(text, target)
    except Exception as e:
        logger.warning('[STT] zh variant conversion failed, keeping raw transcript: %s', e)
        return text
    return converted or text
