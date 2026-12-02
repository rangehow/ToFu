"""Bounded LaTeX source-tree scaffolding and portable ZIP export (Rust-backed)."""

from __future__ import annotations

import base64
from collections.abc import Mapping
import time
from typing import Any

from lib.research import _rust_bridge as _rb


def latex_escape(value: Any) -> str:
    return str(_rb.call('research_latex_escape', {'value': value}, sanitize=True))


def scaffold_source_files(program: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Merge a conference-shaped source scaffold without overwriting edits."""
    return _rb.call(
        'research_scaffold_source_files',
        {'program': program, 'now_ts': int(time.time())},
        sanitize=True,
    )


def export_source_zip(program: Mapping[str, Any]) -> bytes:
    """Return a deterministic ZIP of normalized manuscript sources."""
    b64 = _rb.call('research_export_source_zip_b64', {'program': program}, sanitize=True)
    return base64.b64decode(b64)


__all__ = ['export_source_zip', 'latex_escape', 'scaffold_source_files']
