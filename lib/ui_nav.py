"""UI-jump directory: render contracts/ui_nav_targets_v1.json for the model (pure-Rust backed)."""

from __future__ import annotations

from functools import lru_cache
import json
from pathlib import Path

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

_CONTRACT_PATH = (
    Path(__file__).resolve().parents[1] / 'contracts' / 'ui_nav_targets_v1.json'
)
_DESC_MAX_CHARS = 60


@lru_cache(maxsize=1)
def _contract() -> dict:
    return json.loads(_CONTRACT_PATH.read_text(encoding='utf-8'))


def build_ui_nav_directory() -> str:
    """Render the directory block; '' when the contract is missing/invalid."""
    try:
        doc = _contract()
    except Exception as exc:
        logger.debug('[UiNav] contract unavailable, skipping nav block: %s', exc)
        return ''
    return str(_rust_call('ui_nav.build_directory', {'doc': doc}, sanitize=True, strict=False))


__all__ = ['build_ui_nav_directory']
