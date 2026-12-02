"""Pure cache-key contracts for report second-pass artifacts — Rust-backed single path."""

from __future__ import annotations

from lib.paper._rust_bridge import call as _rust_call


def insight_lang_key(ui_lang: str) -> str:
    return _rust_call('insight_lang_key', {'ui_lang': ui_lang or ''})


def termfill_lang_key(ui_lang: str) -> str:
    return _rust_call('termfill_lang_key', {'ui_lang': ui_lang or ''})


def checkpoints_lang_key(ui_lang: str) -> str:
    return _rust_call('checkpoints_lang_key', {'ui_lang': ui_lang or ''})


def report_reopen_sibling_langs(ui_lang: str) -> tuple[str, str, str]:
    """Return every additive artifact needed to reopen one plain report."""
    return tuple(_rust_call('report_reopen_sibling_langs', {'ui_lang': ui_lang or ''}))


__all__ = [
    'checkpoints_lang_key',
    'insight_lang_key',
    'report_reopen_sibling_langs',
    'termfill_lang_key',
]
