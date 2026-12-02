"""lib/conv_config — Conversation config + settings resolution facade (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

from lib.conv_config._legacy import (  # noqa: E402,F401
    _LEGACY_PRESET_TO_DEPTH,
    _LEGACY_PRESET_TO_MODEL,
    canonicalise_model_id,
    extract_legacy_thinking_depth,
)
from lib.conv_config._translate import (  # noqa: E402,F401
    AUTO_TRANSLATE_DEFAULT,
    TRANSLATE_TARGET_DEFAULT,
    resolve_auto_translate,
    resolve_translate_target,
    target_lang_code,
)
from lib.conv_config._flow import _parse_active_flow  # noqa: E402,F401
from lib.conv_config._util import _coerce_bool, _first_defined, _pick  # noqa: E402,F401
from lib.conv_config._resolve import resolve_conv_config, resolve_conv_settings  # noqa: E402,F401

__all__ = [
    'resolve_conv_config', 'resolve_conv_settings',
    'canonicalise_model_id', 'extract_legacy_thinking_depth',
    'resolve_auto_translate', 'AUTO_TRANSLATE_DEFAULT',
    'resolve_translate_target', 'target_lang_code', 'TRANSLATE_TARGET_DEFAULT',
]
