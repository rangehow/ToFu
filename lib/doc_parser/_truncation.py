"""lib/doc_parser/_truncation.py — Canonical truncation warnings (Rust-backed)."""

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

UNITS = ('rows', 'columns', 'chars', 'slides', 'sheets')


def truncation_warning(kept, total, unit, scope='', detail=''):
    """Build the one canonical truncation sentence."""
    res = _tail_call(
        'doc_parser.truncation_warning',
        {
            'kept': kept,
            'total': total,
            'unit': str(unit),
            'scope': str(scope or ''),
            'detail': str(detail or ''),
        },
        sanitize=True,
        strict=False,
    )
    if not res['valid_unit']:
        logger.warning(
            '[DocParser] truncation_warning got unknown unit %r; add it to UNITS deliberately',
            unit,
        )
    return str(res['warning'])
