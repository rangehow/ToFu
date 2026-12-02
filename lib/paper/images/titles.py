"""Recover paper titles, backfill library metadata, and repair report headings."""

import uuid

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

from lib.paper_identity import _safe_hash_dir
from ..library_repository import PaperLibraryRepository

logger = get_logger(__name__)


def lookup_paper_title(phash: str, *, user_id: int) -> str:
    """Return this owner's stored title for ``phash``, or ``''``."""
    if not _safe_hash_dir(phash):
        return ''
    try:
        identity = PaperLibraryRepository(user_id).identity(
            phash, max_text_chars=0)
    except Exception as e:
        logger.warning('[Paper:Report] Title lookup failed for hash=%s: %s', phash, e)
        return ''
    if identity is None:
        logger.info('[Paper:Report] No paper_library row for hash=%s — title prepend skipped', phash)
        return ''
    title = identity.title.strip()
    if title:
        return title
    arxiv = identity.arxiv_id.strip()
    return f'arXiv:{arxiv}' if arxiv else ''


def extract_title_from_report(report_md: str) -> str:
    """Pull the paper title out of the report's Paper Card table."""
    if not report_md:
        return ''
    return _rust_call('extract_title_from_report', {'report_md': report_md})


def backfill_library_title(phash: str, new_title: str, *, user_id: int) -> str:
    """Backfill a recovered title on this owner's matching library rows."""
    new_title = (new_title or '').strip()
    if not _safe_hash_dir(phash) or not new_title:
        return ''
    try:
        result = PaperLibraryRepository(user_id).backfill_title(
            phash,
            new_title,
            command_id=f'paper.library.title.backfill:{uuid.uuid4().hex}',
        )
    except Exception as e:
        logger.warning('[Paper:Report] Title backfill failed for hash=%s: %s', phash, e)
        return ''
    updated = int(result.get('updated') or 0)
    if updated:
        logger.info('[Paper:Report] Backfilled %d title row(s) for hash=%s: %.120s',
                    updated, phash, new_title)
    else:
        logger.info('[Paper:Report] Title backfill skipped for hash=%s — '
                    'no placeholder row', phash)
    return str(result.get('title') or new_title)


def is_placeholder_title(t: str) -> bool:
    """True when a title is empty or a bare ``arXiv:<id>`` placeholder."""
    return bool(_rust_call('is_placeholder_title', {'title': t or ''}))


def ensure_title_heading(report_md: str, phash: str, *, user_id: int) -> str:
    """Idempotently give a report a correct `# Title` heading."""
    if not report_md:
        return report_md
    card_title = extract_title_from_report(report_md)
    fallback_title = card_title or lookup_paper_title(phash, user_id=user_id)
    return _rust_call(
        'ensure_title_heading_with_fallback',
        {'report_md': report_md, 'fallback_title': fallback_title},
    )
