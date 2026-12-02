"""Tunable constants + module state for the compaction package (leaf module)."""

import os
import threading

from lib.log import get_logger
from runtime_path_policy import get_runtime_base

logger = get_logger(__name__)

# Layer 1 — Micro-compaction
MICRO_HOT_TAIL = 40
MICRO_HOT_TAIL_TOKENS = 48_000
MICRO_COMPACT_THRESHOLD = 2000
_THINKING_HOT_TAIL = 20

# Layer 2 / Force compact
_SUMMARY_TRIGGER_RATIO = 0.90
_COORDINATOR_WORKING_SET_TOKENS = 180_000
_CONTEXT_BUDGET_DIAGNOSTIC_RATIO = 0.70
_USER_VERBATIM_BUDGET_TOKENS = 4096
_USER_VERBATIM_MAX_MESSAGES = 8
_SUMMARY_MAX_TOKENS = 2200
_SUMMARY_DISPATCH_MAX_TOKENS = 65_536
_AUTO_COMPACT_MIN_PAYBACK_ROUNDS = 1.0
_AUTO_COMPACT_MIN_REDUCTION_RATIO = 0.05
_SUMMARY_INPUT_CHAR_CAP = 64_000


def summary_input_char_cap() -> int:
    """Resolve the summary-input char ceiling (fail-open, clamped to [20k, 400k])."""
    raw = (os.environ.get('TOFU_SUMMARY_INPUT_CHAR_CAP') or '').strip()
    if not raw:
        return _SUMMARY_INPUT_CHAR_CAP
    try:
        val = int(raw)
    except (ValueError, TypeError) as e:
        logger.debug('[Compact] TOFU_SUMMARY_INPUT_CHAR_CAP=%r not an int (%s) — using default %d', raw, e, _SUMMARY_INPUT_CHAR_CAP)
        return _SUMMARY_INPUT_CHAR_CAP
    return max(20_000, min(400_000, val))


_SUMMARY_COOLDOWN = 30.0
_DEFAULT_CONTEXT_LIMIT = 1_000_000
_OUTPUT_RESERVE = 128_000
_COMPACTION_RESERVE = 8_000
_COMPACT_TOOL_NAME = 'context_compact'
_ARCHIVE_RETENTION_DEFAULT = 50


def archive_retention() -> int:
    """Resolve per-conversation transcript_archive retention (0 = unlimited)."""
    raw = (os.environ.get('TOFU_COMPACTION_ARCHIVE_RETENTION') or '').strip()
    if not raw:
        return _ARCHIVE_RETENTION_DEFAULT
    try:
        val = int(raw)
    except (ValueError, TypeError) as e:
        logger.debug('[Compact] TOFU_COMPACTION_ARCHIVE_RETENTION=%r not an int (%s) — using default %d', raw, e, _ARCHIVE_RETENTION_DEFAULT)
        return _ARCHIVE_RETENTION_DEFAULT
    return val if val > 0 else 0


# Wire-size safety (gateway HTTP 413)
_WIRE_BYTE_SOFT_LIMIT = 4 * 1024 * 1024
_WIRE_IMAGE_KEEP_TAIL = 2

# Turn-based preservation + intra-turn compaction
_PRESERVE_BUDGET_RATIO = 0.30
_MAX_PRESERVE_TURNS = 16
_INTRA_TURN_HOT_ROUNDS = 8
_MANUAL_INTRA_TURN_HOT_ROUNDS = _INTRA_TURN_HOT_ROUNDS
_MANUAL_COMPACT_MIN_TOKENS = 4000
_MANUAL_RECONCILE_BUDGET_SEC = 3.0
_MANUAL_RECONCILE_HARD_ITER_CAP = 1000


def manual_reconcile_budget_sec() -> float:
    """Resolve the manual /compact reconcile time budget in seconds (fail-open)."""
    raw = (os.environ.get('TOFU_MANUAL_RECONCILE_BUDGET_SEC') or '').strip()
    if not raw:
        return _MANUAL_RECONCILE_BUDGET_SEC
    try:
        val = float(raw)
    except (ValueError, TypeError) as e:
        logger.debug('[Compact] TOFU_MANUAL_RECONCILE_BUDGET_SEC=%r not a float (%s) — using default %.1f', raw, e, _MANUAL_RECONCILE_BUDGET_SEC)
        return _MANUAL_RECONCILE_BUDGET_SEC
    return val if val > 0 else 0.001


# Vision-API image token estimates
_IMAGE_TOKENS_LOW = 85
_IMAGE_TOKENS_HIGH = 800
_IMAGE_TOKENS_DEFAULT = _IMAGE_TOKENS_HIGH

# Layer 0 — Tool Result Budgeting
_BUDGET_EXEMPT_TOOLS = frozenset({'read_files', 'load_skill'})
TOOL_RESULT_MAX_CHARS: dict[str, int] = {
    'read_files': 0,
    'load_skill': 0,
    'search_files': 30_000,
    'grep_search': 30_000,
    'find_files': 20_000,
    'list_dir': 15_000,
    'run_command': 40_000,
    'fetch_url': 50_000,
    'web_search': 30_000,
    'browser_read_page': 40_000,
    'browser_research_page': 80_000,
    'browser_devtools': 60_000,
    'browser_execute_js': 30_000,
    'get_conversation': 100_000,
}
_DEFAULT_TOOL_RESULT_MAX = 60_000
_PERSIST_DIR_BASE = os.path.join(get_runtime_base(), 'data', 'tool-results')
_PERSIST_PREVIEW_CHARS = 2000
MAX_ROUND_TOOL_RESULTS_CHARS = 300_000
_SINGLE_RESULT_HARD_CEILING_CHARS = 800_000

# Internal cooldown state shared across _tokens / _layer2 / _reactive
_summary_cooldowns: dict[str, float] = {}
_cooldown_lock = threading.Lock()
