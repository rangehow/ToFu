"""Minimal, bounded BibTeX entry extraction for citation auditing (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass

from lib.paper._rust_bridge import call as _rust_call

MAX_ENTRIES = 4096


@dataclass(frozen=True)
class BibEntry:
    key: str
    entry_type: str
    line: int


def parse_entries(text: str, *, max_entries: int = MAX_ENTRIES) -> tuple[list[BibEntry], list[str]]:
    """Return (entries, duplicate_keys); scanning never raises on bad input."""
    res = _rust_call('parse_bib_entries', {'text': text or '', 'max_entries': int(max_entries)})
    entries = [
        BibEntry(row['key'], row['entry_type'], int(row['line']))
        for row in (res.get('entries') or [])
    ]
    return entries, list(res.get('duplicates') or [])
