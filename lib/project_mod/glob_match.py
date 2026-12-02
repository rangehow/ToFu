"""Model-facing file globs shared by ``search_files`` and ``find_files``.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).

Entry points: ``compile_glob``, ``ProjectGlob``, ``GlobPatternError``.
"""

from __future__ import annotations

import base64

from lib.project_mod import _rust_bridge


class GlobPatternError(ValueError):
    """A refused glob; the message names the repair."""


class ProjectGlob:
    """One validated glob. ``matches`` takes a '/'-separated path relative to
    the project root; a bare file name suffices when ``name_only``."""

    __slots__ = ('glob', 'anchored', 'name_only', '_handle', '_case_sensitive')

    def __init__(self, glob: str, anchored: bool, name_only: bool, handle: int,
                 case_sensitive: bool):
        self.glob = glob
        self.anchored = anchored
        self.name_only = name_only
        self._handle = handle
        self._case_sensitive = case_sensitive

    def matches(self, path: str) -> bool:
        try:
            path.encode('utf-8')
            payload = {
                'handle': self._handle,
                'glob': self.glob,
                'case_sensitive': self._case_sensitive,
                'path': path,
            }
        except UnicodeEncodeError:
            raw = path.encode('utf-8', 'surrogateescape')
            payload = {
                'handle': self._handle,
                'glob': self.glob,
                'case_sensitive': self._case_sensitive,
                'path_b64': base64.b64encode(raw).decode('ascii'),
            }
        return bool(_rust_bridge.call('glob_match', payload))

    def grep_includes(self, argv_budget: int) -> list[str] | None:
        return _rust_bridge.call('glob_grep_includes', {
            'handle': self._handle,
            'glob': self.glob,
            'case_sensitive': self._case_sensitive,
            'argv_budget': int(argv_budget),
        })


def compile_glob(glob: str, *, case_sensitive: bool = False) -> ProjectGlob:
    """Parse *glob*; raise ``GlobPatternError`` for a refused spelling."""
    if not glob:
        raise GlobPatternError("empty glob: use '*' to select every file")
    try:
        glob.encode('utf-8')
    except UnicodeEncodeError:
        raise GlobPatternError('glob is not valid UTF-8 text') from None
    res = _rust_bridge.call('glob_compile', {
        'glob': glob,
        'case_sensitive': bool(case_sensitive),
    })
    return ProjectGlob(
        glob=res['glob'],
        anchored=bool(res['anchored']),
        name_only=bool(res['name_only']),
        handle=int(res['handle']),
        case_sensitive=bool(case_sensitive),
    )


__all__ = ['GlobPatternError', 'ProjectGlob', 'compile_glob']
