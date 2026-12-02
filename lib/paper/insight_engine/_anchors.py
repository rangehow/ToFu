"""Deterministic anchor resolution — Rust-backed single path."""

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

_FUZZY_THRESHOLD = 0.6


def extract_report_headings(report_md):
    """Return the report's h2/h3 headings in document order."""
    return _rust_call('extract_report_headings', {'report_md': report_md or ''})


def resolve_anchor(anchor_text, headings):
    """Resolve one nominated anchor to a heading index, or ``None``."""
    if not anchor_text or not headings:
        return None
    return _rust_call(
        'resolve_anchor',
        {'anchor_text': str(anchor_text), 'headings': sanitize_json(list(headings))},
    )


def resolve_insight_anchors(insight, report_md):
    """Resolve every nominated anchor in an insight dict, in place."""
    if not isinstance(insight, dict):
        return {'nominated': 0, 'resolved': 0}
    res = _rust_call(
        'resolve_insight_anchors',
        {'insight': sanitize_json(insight), 'report_md': report_md or ''},
    )
    updated = res['insight']
    stats = res['stats']
    if isinstance(updated, dict):
        for list_key in ('connections', 'provocations'):
            src_list = updated.get(list_key)
            dst_list = insight.get(list_key)
            if isinstance(src_list, list) and isinstance(dst_list, list):
                for dst, src in zip(dst_list, src_list):
                    if isinstance(dst, dict) and isinstance(src, dict) and 'anchor_idx' in src:
                        dst['anchor_idx'] = src['anchor_idx']
    if stats.get('nominated'):
        logger.info('[Paper:Insight] anchor resolution — %d/%d nominated resolved',
                    stats['resolved'], stats['nominated'])
    return stats
