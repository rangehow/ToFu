"""Shared lexical evidence for ranking, fetch admission and page excerpts.

Authoritative implementation lives in ``rust/src/lexical.rs``, invoked via
``tofu_search._native`` (in-process) or ``tofu-search-cli``.
"""

from __future__ import annotations

import importlib

from tofu_search._rust_bridge import bridge as _rb

_native = importlib.import_module('tofu_search._native_kernels').native


def matching_text(text) -> str:
    """Boundary-preserving subject matching, including stop words and symbols."""
    return _rb.call('lexical', {'action': 'matching_text', 'text': text or ''})


def tokenize(text: str) -> list[str]:
    """Unicode words and contiguous CJK bigrams, with stable normalization."""
    return _rb.call('lexical', {'action': 'tokenize', 'text': text or ''})


def subject_terms(query: str) -> set[str]:
    """Query-subject terms for evidence coverage, in the ``tokenize`` space."""
    return set(_rb.call('lexical', {'action': 'subject_terms', 'text': query or ''}))


def query_subject(query: str) -> str:
    """Remove retrieval constraints, preserving quoted subject literals."""
    return _rb.call('lexical', {'action': 'query_subject', 'text': query or ''})


PYTHON_KERNELS = {
    'tokenize': tokenize,
    'matching_text': matching_text,
    'subject_terms': subject_terms,
    'query_subject': query_subject,
}
if _native is not None:
    tokenize = _native.tokenize
    matching_text = _native.matching_text
    subject_terms = _native.subject_terms
    query_subject = _native.query_subject
