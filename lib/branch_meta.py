"""lib/branch_meta.py — Branch title -> icon classification (pure-Rust backed)."""

from __future__ import annotations

from typing import Optional

from lib._core_lib_rust_bridge import call as _rust_call


def branch_auto_icon(title: Optional[str]) -> str:
    """Return the icon for a branch title."""
    return str(classify_branch_title(title).get('icon') or '')


def classify_branch_title(title: Optional[str]) -> dict:
    """Classify a branch title. Returns ``{'icon': str, 'kind': str}``."""
    return dict(_rust_call('branch_meta.classify', {
        'title': title if isinstance(title, str) else None,
    }))


__all__ = ['branch_auto_icon', 'classify_branch_title']
