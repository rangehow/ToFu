"""Unified auto-translate trigger & target-language resolution (Rust-backed)."""

from __future__ import annotations

from typing import Mapping, Optional

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

AUTO_TRANSLATE_DEFAULT = False
TRANSLATE_TARGET_DEFAULT = 'Chinese'


def _norm_sources(sources: tuple[Optional[Mapping], ...]) -> list[dict | None]:
    return [dict(src) if isinstance(src, Mapping) else None for src in sources]


def resolve_translate_target(*sources: Optional[Mapping]) -> str:
    return str(_tail_call(
        'conv_config.resolve_translate_target',
        {'sources': _norm_sources(sources)},
        sanitize=True,
        strict=False,
    ))


def target_lang_code(target_name: str) -> str:
    return str(_tail_call(
        'conv_config.target_lang_code',
        {'target_name': target_name},
        sanitize=True,
        strict=False,
    ))


def resolve_auto_translate(*sources: Optional[Mapping]) -> bool:
    return bool(_tail_call(
        'conv_config.resolve_auto_translate',
        {'sources': _norm_sources(sources)},
        sanitize=True,
        strict=False,
    ))
