"""Repetition-loop detection + truncation for translation outputs."""

from lib.knowledge import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _dedup_repetition_loop(text, max_repeats=3):
    """Detect and truncate repetition loops in translation output."""
    res = _rust_bridge.call('translate_dedup_repetition_loop', {
        'text': text, 'max_repeats': max_repeats,
    })
    for msg in res['warnings']:
        logger.warning('%s', msg)
    return res['text'], bool(res['truncated'])


def _dedup_inline_loop(line, max_repeats=3, min_unit=50, max_unit=600, sample_step=10):
    """Detect and truncate a repeating substring block within a single line."""
    res = _rust_bridge.call('translate_dedup_inline_loop', {
        'line': line, 'max_repeats': max_repeats, 'min_unit': min_unit,
        'max_unit': max_unit, 'sample_step': sample_step,
    })
    for msg in res['warnings']:
        logger.warning('%s', msg)
    return res['text'], bool(res['truncated'])
