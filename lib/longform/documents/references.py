"""Citation truth gate for the document pipeline's delivery stage.

Responsibility: every key the delivered text cites must be a real work whose
bibliographic record matches its bibliography entry. The gate reuses the
PID-anchored citation stack instead of parsing anything itself:
``lib.paper.citations.collect_entries`` reads the full bibliography (dossier
plus novelty) and ``lib.paper.citations.verify_entries`` resolves each cited
key against OpenAlex (DOI preferred, otherwise title search), applying the
existing contract in ``docs/PAPER_CITATIONS.md`` — 0.85 title similarity,
year ±1, first-author surname, and OpenAlex's retraction flag.

A row is admitted only as ``verified`` and only when the entry carries a
title, its ordered authors and a year. ``mismatch``, ``not_found`` (including
a cited key with no bibliography entry), ``retracted`` and ``unverified``
(verification did not complete: the per-call budget was exhausted, or the
entry has neither DOI nor title) refuse delivery. A backend that cannot be
reached is ``unverifiable`` and also refuses: there is no offline bypass.

This module verifies bibliographic existence and metadata only. Whether a
cited work actually supports the sentence citing it is not decidable from a
public index; ``paper.claims-supported`` remains an independent reviewer
judgement and is not presented as a machine gate here.

Entry points: ``check``, ``describe``.
Dependencies: ``lib.paper.citations`` (the one verifier), ``provenance.cite_keys``
(the pipeline's one ``\\cite`` parser).
"""
from __future__ import annotations

from lib.paper import citations

from .provenance import cite_keys

__all__ = ['check', 'describe']


def _metadata(entry: dict | None) -> dict:
    """The bibliography claim a verification is tested against, in order."""
    entry = entry or {}
    authors = [str(name) for name in entry.get('authors') or [] if str(name).strip()]
    if not authors and entry.get('author'):
        authors = [str(entry['author'])]
    return {'title': str(entry.get('title') or '').strip(),
            'authors': authors,
            'year': str(entry.get('year') or '').strip(),
            'doi': str(entry.get('doi') or '').strip()}


def _status(row: dict, metadata: dict) -> tuple[str, str]:
    """Map one ``verify_entries`` row to the gate's status vocabulary."""
    status = str(row.get('status') or 'unverified')
    reason = str(row.get('reason') or '')
    if status == 'skipped':
        # ``backend_unavailable`` is the verifier's transport/backend failure;
        # every other skip is an incomplete check, not a network outage.
        if reason == 'backend_unavailable':
            return 'unverifiable', reason
        return 'unverified', reason or 'verification_skipped'
    if status not in ('verified', 'mismatch', 'not_found', 'retracted'):
        return 'unverified', reason or f'unknown_status:{status}'
    if status == 'verified':
        missing = [name for name in ('title', 'authors', 'year') if not metadata[name]]
        if missing:
            return 'unverified', 'missing_bib_metadata:' + ','.join(missing)
    return status, reason


def _mismatch_detail(row: dict) -> str:
    evidence, bib = row.get('evidence') or {}, row.get('bib') or {}
    parts = []
    if evidence.get('matched_title'):
        parts.append(f"title {bib.get('title')!r} vs "
                     f"{evidence['matched_title']!r} "
                     f"(similarity {evidence.get('similarity')})")
    if bib.get('year') and evidence.get('matched_year'):
        parts.append(f"year {bib['year']} vs {evidence['matched_year']}")
    authors, matched = bib.get('authors') or [], evidence.get('matched_authors') or []
    if authors and matched:
        parts.append(f"first author {authors[0]!r} vs {matched[0]!r}")
    return '; '.join(parts) or 'title, year or first-author check failed'


def describe(row: dict) -> str:
    """One refused citation, as a deliver-gate error names it."""
    status, reason = row['status'], row.get('reason') or ''
    if status == 'not_found' and reason == 'missing_bib_entry':
        detail = 'no bibliography entry has this key'
    elif status == 'not_found':
        detail = 'the scholarly index has no matching work'
    elif status == 'retracted':
        detail = 'the scholarly index marks the work as retracted'
    elif status == 'unverifiable':
        detail = ('the scholarly index was unavailable, so the citation could '
                  'not be verified')
    elif status == 'unverified':
        detail = f'verification did not complete ({reason or "skipped"})'
    elif status == 'mismatch':
        detail = _mismatch_detail(row)
    else:
        detail = reason
    return f'deliver.references: citation {row["key"]!r} is {status}: {detail}'


def check(texts: dict[str, str], bib_text: str) -> dict:
    """Verify every cited key in ``texts`` against ``bib_text``.

    Returns ``{'rows', 'cited', 'checked', 'failures'}``. ``rows`` carry the
    key, the gate status, the bibliography metadata (title, ordered authors,
    year, DOI) and the verifier's evidence. Every row must be ``verified``;
    ``failures`` names each refused key and is what the deliver gate reports.
    """
    entries = {entry['key']: entry
               for entry in citations.collect_entries(bib_text or '')}
    cited = sorted({key for text in (texts or {}).values()
                    for key, _offset in cite_keys(text)})
    rows, present = [], []
    for key in cited:
        entry = entries.get(key)
        if entry is None:
            rows.append({'key': key, 'status': 'not_found',
                         'reason': 'missing_bib_entry',
                         'bib': _metadata(None), 'evidence': {}})
        else:
            present.append(entry)
    # ``verify_entries`` is bounded per call (docs/PAPER_CITATIONS.md); page
    # over the cited entries with that same contract, never a second check.
    verified = {}
    for start in range(0, len(present), citations.VERIFY_MAX_ENTRIES):
        page = present[start:start + citations.VERIFY_MAX_ENTRIES]
        for row in citations.verify_entries(page):
            verified[row.get('key')] = row
    for entry in present:
        key = entry['key']
        row = verified.get(key) or {'key': key, 'status': 'unverified',
                                    'reason': 'no_verification_row',
                                    'evidence': {}}
        metadata = _metadata(entry)
        status, reason = _status(row, metadata)
        rows.append({'key': key, 'status': status, 'reason': reason,
                     'bib': metadata, 'evidence': row.get('evidence') or {}})
    rows.sort(key=lambda row: row['key'])
    failures = [describe(row) for row in rows if row['status'] != 'verified']
    return {
        'rows': rows,
        'cited': cited,
        'checked': {'citations': len(cited),
                    'verified': sum(1 for row in rows if row['status'] == 'verified')},
        'failures': failures,
    }
