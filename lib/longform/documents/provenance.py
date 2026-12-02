"""Number and citation provenance: the document pipeline's no-invented-numbers gate (Rust-backed)."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb

__all__ = ['SourcePool', 'check', 'check_texts', 'cite_keys', 'content_view', 'describe']


def content_view(text: str, *, comments: bool = True) -> str:
    """``text`` with LaTeX layout and identifiers blanked; offsets preserved."""
    return str(_rb.call('longform_content_view', {'text': text or '', 'comments': bool(comments)}))


def cite_keys(text: str) -> list[tuple[str, int]]:
    """``(key, offset)`` of every ``\\cite*`` key, ignoring comments."""
    rows = _rb.call('longform_cite_keys', {'text': text or ''})
    return [(k, int(off)) for k, off in rows]


class SourcePool:
    """Every number and citation key the sources state, indexed in pure Rust."""

    def __init__(self, sources: dict[str, str], bib_keys=()):
        clean_sources = {str(k): (v or '') for k, v in (sources or {}).items()}
        clean_bib = [str(k) for k in (bib_keys or ())]
        self._handle = int(_rb.call(
            'longform_source_pool_create',
            {'sources': clean_sources, 'bib_keys': clean_bib},
        ))
        self._gen = _rb.daemon_generation()

    def __del__(self):
        handle = getattr(self, '_handle', None)
        if handle is not None:
            _rb.queue_drop(
                'longform_source_pool_drop',
                {'handle': handle},
                getattr(self, '_gen', None),
            )
            self._handle = None

    def trace(self, token: str, *, percent: bool = False) -> dict | None:
        """How ``token`` traces to a source: exact, rounded or rescaled; else None."""
        return _rb.call(
            'longform_source_pool_trace',
            {'handle': self._handle, 'token': str(token), 'percent': bool(percent)},
        )


def check(outputs: dict[str, str], pool: SourcePool, *, latex: bool = True) -> dict:
    """Trace every number and citation in ``outputs`` (``{name: text}``)."""
    clean_outputs = {str(k): (v or '') for k, v in (outputs or {}).items()}
    return _rb.call(
        'longform_source_pool_check',
        {'handle': pool._handle, 'outputs': clean_outputs, 'latex': bool(latex)},
    )


def check_texts(outputs: dict[str, str], sources: dict[str, str], *, bib_keys=(),
                latex: bool = True) -> dict:
    """``check`` against a pool built from ``sources`` and ``bib_keys``."""
    clean_outputs = {str(k): (v or '') for k, v in (outputs or {}).items()}
    clean_sources = {str(k): (v or '') for k, v in (sources or {}).items()}
    clean_bib = [str(k) for k in (bib_keys or ())]
    return _rb.call(
        'longform_check_texts',
        {
            'outputs': clean_outputs,
            'sources': clean_sources,
            'bib_keys': clean_bib,
            'latex': bool(latex),
        },
    )


def describe(row: dict) -> str:
    """One unsourced item, as a gate error names it."""
    return str(_rb.call('longform_provenance_describe', {'row': row}, sanitize=True))
