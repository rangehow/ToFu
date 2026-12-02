"""Existing LaTeX drafts: snapshot, expand, section, edit in place, diff (Rust-backed)."""
from __future__ import annotations

import hashlib
from pathlib import Path
import shutil

from lib.research import _rust_bridge as _rb

__all__ = ['snapshot', 'expand', 'sections', 'figures', 'apply_edits',
           'mark_body_end', 'unified_patch', 'tex_files', 'slug', 'reachable_tex',
           'macros', 'expand_macros']

_IGNORED = ('*.aux', '*.log', '*.fls', '*.fdb_latexmk', '*.synctex.gz', '*.blg',
            '*.bbl', '*.out', '*.toc', '*.lof', '*.lot', '__pycache__', '.git',
            '.pipeline', 'build')


def snapshot(paper_dir: Path, destination: Path, *, exclude: tuple[str, ...] = ()) -> dict:
    """Copy the draft tree; return ``{relative path: sha256}``."""
    if destination.exists():
        shutil.rmtree(destination)
    shutil.copytree(paper_dir, destination,
                    ignore=shutil.ignore_patterns(*_IGNORED, *exclude))
    return {str(path.relative_to(destination)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(destination.rglob('*')) if path.is_file()}


def tex_files(root: Path) -> dict[str, str]:
    return {str(path.relative_to(root)): path.read_text(encoding='utf-8', errors='replace')
            for path in sorted(root.rglob('*.tex')) if path.is_file()
            and not path.relative_to(root).parts[0].startswith('_official_sample')}


def expand(root: Path, main: str, *, _seen: frozenset = frozenset()) -> str:
    """Main file text with ``\\input``/``\\include`` inlined (comments kept out)."""
    return str(_rb.call('longform_expand_tex', {'root': str(root), 'main': str(main)}))


def macros(text: str) -> dict:
    """The document's own macro definitions."""
    raw = _rb.call('longform_macros', {'text': text or ''})
    cmds = {k: (int(v[0]), str(v[1])) for k, v in (raw.get('commands') or {}).items()}
    return {
        'commands': cmds,
        'tables': dict(raw.get('tables') or {}),
        'lookups': dict(raw.get('lookups') or {}),
    }


def expand_macros(text: str, defined: dict) -> str:
    """``text`` with the document's own macros expanded (reading view only)."""
    return str(_rb.call(
        'longform_expand_macros',
        {'text': text or '', 'defined': defined},
        sanitize=True,
    ))


def reachable_tex(root: Path, main: str) -> set[str]:
    """Relative paths of ``main`` and every ``.tex`` it inputs, transitively."""
    return set(_rb.call('longform_reachable_tex', {'root': str(root), 'main': str(main)}))


def slug(title: str) -> str:
    return str(_rb.call('longform_slug', {'title': title or ''}))


def sections(expanded: str) -> list[dict]:
    """Numbered body sections before the bibliography/appendix, in order."""
    return _rb.call('longform_sections', {'expanded': expanded or ''})


def figures(expanded: str) -> list[dict]:
    return _rb.call('longform_figures', {'expanded': expanded or ''})


def apply_edits(files: dict[str, str], edits: list[dict]) -> tuple[dict, list, list]:
    """Apply ``{old, new}`` edits; return (new files, applied, rejected)."""
    res = _rb.call(
        'longform_apply_edits',
        {'files': dict(files), 'edits': list(edits)},
        sanitize=True,
    )
    return res['files'], res['applied'], res['rejected']


def mark_body_end(main_text: str, label: str, unlimited_sections: tuple[str, ...]) -> str:
    """Insert ``\\label{label}`` where the page-limited body ends."""
    return str(_rb.call(
        'longform_mark_body_end',
        {
            'main_text': main_text or '',
            'label': str(label),
            'unlimited_sections': list(unlimited_sections),
        },
    ))


def unified_patch(original: dict[str, str], revised: dict[str, str]) -> str:
    return str(_rb.call(
        'longform_unified_patch',
        {'original': dict(original), 'revised': dict(revised)},
    ))
