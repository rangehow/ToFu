"""lib/pdf_parser/vlm/_config.py — VLM parse configuration & model discovery (pure-Rust prompt)."""

import os
import sys

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
_VLM_SYSTEM_PROMPT = _rust_bridge.call('pdf_vlm_system_prompt')


def _env_int(name: str, default: int, lo: int = 1, hi: int = 1024) -> int:
    """Parse an env var as an int, with bounds. Logs at debug on bad input."""
    raw = os.environ.get(name)
    res = _rust_bridge.call('pdf_vlm_parse_env_int', {
        'raw': raw, 'default': int(default), 'lo': int(lo),
        'hi': min(int(hi), (1 << 63) - 1) if hi != sys.maxsize else (1 << 63) - 1,
    })
    if res['invalid']:
        logger.debug('[PDF] %s=%r ignored, using default %d', name, raw, default)
    return int(res['value'])


def _get_vlm_models() -> list[str]:
    """Return list of available VLM-capable models for parallel dispatch."""
    try:
        from lib.llm_dispatch import get_dispatcher
        seen = list(dict.fromkeys(s.model for s in get_dispatcher().pick_best_slots('vision', n=10)))
        if seen:
            return seen
    except Exception as e:
        logger.warning('[PDF] VLM model discovery via dispatcher failed, using fallback: %s',
                       e, exc_info=True)
    from lib import GEMINI_MODEL
    return [GEMINI_MODEL or 'gemini-2.5-flash']
