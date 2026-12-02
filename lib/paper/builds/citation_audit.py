"""Source-level citation/reference audit for one frozen build snapshot (Rust-backed)."""
from __future__ import annotations

import re
from pathlib import Path

from lib.paper._rust_bridge import call as _rust_call

from .contract import limit as limit
from .errors import BuildError
from .sources import read_source

_AUDIT_BUDGET_BYTES = 8 * 1024 * 1024
_MAX_ROWS = 24

_REF = re.compile(
    r'\\(?:ref|eqref|autoref|cref|Cref|vref|vpageref|pageref|nameref)'
    r'\s*(?:\[[^\]]{0,200}\])?\s*\{([^}]{1,512})\}')
_LABEL = re.compile(r'\\label\s*\{([^}]{1,512})\}')
_STRIP_COMMENTS = re.compile(r'(?<!\\)%[^\n]*')


def audit_citations(snapshot_root: Path, files: tuple[dict, ...] | list[dict],
                    existing: list[dict] | None = None) -> list[dict]:
    """Audit ``\\cite``/``\\ref`` against .bib entries/``\\label`` in frozen sources."""
    tex_paths = [row['path'] for row in files
                 if row['path'].lower().endswith(('.tex', '.ltx'))]
    bib_paths = [row['path'] for row in files if row['path'].lower().endswith('.bib')]
    if not tex_paths and not bib_paths:
        return []
    budget = {'bytes': 0}

    def read(path: str) -> str:
        if budget['bytes'] > _AUDIT_BUDGET_BYTES:
            raise BuildError('audit_limit', 'Citation audit byte budget reached')
        data = read_source(snapshot_root, snapshot_root / path,
                           limit=_AUDIT_BUDGET_BYTES - budget['bytes'] + 1)
        budget['bytes'] += len(data)
        return data.decode('utf-8', errors='replace')

    tex_files = [[path, read(path)] for path in tex_paths]
    bib_files = [[path, read(path)] for path in bib_paths]
    return _rust_call('audit_citations_from_texts', {
        'tex_files': tex_files,
        'bib_files': bib_files,
        'existing': list(existing or []),
    })
