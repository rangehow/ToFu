"""Audit a finished report for missing or dangling glossary definitions — Rust-backed single path."""

from __future__ import annotations

import re

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

from ._acronyms import (
    _extract_acronyms,
    _is_common_word,
    _is_named_entity,
    _strip_code,
)
from ._glossary import _parse_glossary
from ._sections import (
    _CARD_HDR_RE,
    _GLOSSARY_HDR_RE,
    _is_inline_defined,
    _only_in_related_work,
    _split_sections,
)

logger = get_logger(__name__)

__all__ = ['build_terminology_audit']


def __getattr__(name: str):
    if name == '_WELL_KNOWN_ACRONYMS':
        raw = _rust_call('terminology_constants', {})
        val = frozenset(raw['well_known_acronyms'])
        globals()['_WELL_KNOWN_ACRONYMS'] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _well_known_set() -> frozenset[str]:
    if '_WELL_KNOWN_ACRONYMS' not in globals():
        return __getattr__('_WELL_KNOWN_ACRONYMS')
    return globals()['_WELL_KNOWN_ACRONYMS']


def _find_missing_terms(sections, glossary_terms_ci, full_body=''):
    """Find missing terms using Rust-backed primitives (supports suppressor hooks)."""
    wk = _well_known_set()
    missing = []
    seen: set[str] = set()
    for header, body in sections:
        if _GLOSSARY_HDR_RE.search(header) or _CARD_HDR_RE.search(header):
            continue
        clean = _strip_code(body)
        for tok in _extract_acronyms(clean):
            key = tok.upper()
            if key in glossary_terms_ci or key in seen:
                continue
            seen.add(key)
            if key in wk or _is_common_word(tok):
                continue
            if _is_named_entity(tok):
                continue
            if _is_inline_defined(tok, full_body):
                continue
            if _only_in_related_work(tok, sections):
                continue
            evidence = ''
            for line in clean.splitlines():
                if re.search(r'\b' + re.escape(tok) + r'\b', line):
                    evidence = line.strip()[:200]
                    break
            missing.append({
                'term': tok,
                'section': header or '(title)',
                'evidence': evidence,
            })
    return missing


def _find_dangling_refs(glossary, glossary_terms_ci, full_body=''):
    """Find dangling glossary refs using Rust-backed primitives (supports hooks)."""
    wk = _well_known_set()
    dangling = []
    seen: set[tuple[str, str]] = set()
    for term, definition in glossary.items():
        own = term.upper()
        clean = _strip_code(definition)
        for tok in _extract_acronyms(clean):
            key = tok.upper()
            if key == own or key in glossary_terms_ci:
                continue
            if (key in wk or _is_common_word(tok)
                    or _is_named_entity(tok) or _is_inline_defined(tok, full_body)):
                continue
            pair = (own, key)
            if pair in seen:
                continue
            seen.add(pair)
            dangling.append({
                'term': term,
                'referencedTerm': tok,
                'definition': definition[:200],
            })
    return dangling


_ORIG_HOOKS = (
    _find_missing_terms,
    _find_dangling_refs,
    _is_common_word,
    _is_named_entity,
    _is_inline_defined,
    _only_in_related_work,
)


def build_terminology_audit(report_text: str) -> dict | None:
    """Audit a report's glossary for self-containment; return a card or ``None``."""
    if not report_text or not report_text.strip():
        return None
    hooks_unpatched = (
        _find_missing_terms,
        _find_dangling_refs,
        _is_common_word,
        _is_named_entity,
        _is_inline_defined,
        _only_in_related_work,
    ) == _ORIG_HOOKS
    if hooks_unpatched:
        payload: dict = {'report_text': report_text}
        if '_WELL_KNOWN_ACRONYMS' in globals():
            payload['well_known_acronyms'] = sorted(globals()['_WELL_KNOWN_ACRONYMS'])
        result = _rust_call('build_terminology_audit', payload)
        if not result:
            return None
        logger.info('[Paper:TermAudit] %d missing + %d dangling of %d glossary rows',
                    result['counts']['missing'], result['counts']['dangling'],
                    result['glossaryCount'])
        return result

    # Test monkeypatch path: compose via the Rust-backed sibling primitives so
    # negative-control tests patching individual suppressors/finders work.
    sections = _split_sections(report_text)
    glossary_bodies = [body for header, body in sections
                       if _GLOSSARY_HDR_RE.search(header)]
    if not glossary_bodies:
        return None
    glossary: dict[str, str] = {}
    for gb in glossary_bodies:
        glossary.update(_parse_glossary(gb))
    if not glossary:
        return None
    glossary_terms_ci = {t.upper() for t in glossary}
    missing = _find_missing_terms(sections, glossary_terms_ci, report_text)
    dangling = _find_dangling_refs(glossary, glossary_terms_ci, report_text)
    if not missing and not dangling:
        return None
    return {
        'glossaryCount': len(glossary),
        'counts': {'missing': len(missing), 'dangling': len(dangling)},
        'missing': missing,
        'dangling': dangling,
    }
