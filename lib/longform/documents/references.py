"""Citation truth gate for the document pipeline's delivery stage (Rust-backed)."""
from __future__ import annotations

from lib.paper import citations
from lib.research import _rust_bridge as _rb

__all__ = ['check', 'describe']


def _metadata(entry: dict | None) -> dict:
    return _rb.call('longform_reference_metadata', {'entry': entry}, sanitize=True)


def _status(row: dict, metadata: dict) -> tuple[str, str]:
    status, reason = _rb.call(
        'longform_reference_status',
        {'row': row, 'metadata': metadata},
        sanitize=True,
    )
    return str(status), str(reason)


def _mismatch_detail(row: dict) -> str:
    return str(_rb.call('longform_reference_mismatch_detail', {'row': row}, sanitize=True))


def describe(row: dict) -> str:
    """One refused citation, as a deliver-gate error names it."""
    return str(_rb.call('longform_reference_describe', {'row': row}, sanitize=True))


def check(texts: dict[str, str], bib_text: str) -> dict:
    """Verify every cited key in ``texts`` against ``bib_text``."""
    entries = {entry['key']: entry
               for entry in citations.collect_entries(bib_text or '')}
    clean_texts = {str(k): (v or '') for k, v in (texts or {}).items()}
    cited = _rb.call('longform_collect_cited_keys', {'texts': clean_texts})
    present = [entries[key] for key in cited if key in entries]
    verified = {}
    for start in range(0, len(present), citations.VERIFY_MAX_ENTRIES):
        page = present[start:start + citations.VERIFY_MAX_ENTRIES]
        for row in citations.verify_entries(page):
            verified[row.get('key')] = row
    return _rb.call(
        'longform_reconcile_references',
        {
            'cited': cited,
            'entries_by_key': entries,
            'verified_by_key': verified,
        },
        sanitize=True,
    )
