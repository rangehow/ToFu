"""lib/project_mod/write_tools/_text.py — pure text / fuzzy-match / fs-nudge
leaf helpers used by the write operations.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).
"""

from __future__ import annotations

import os
import re

from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)

# Match \uXXXX, \UXXXXXXXX and \xXX escape sequences (literal backslash form).
_UNICODE_ESCAPE_RE = re.compile(r'\\U[0-9a-fA-F]{8}|\\u[0-9a-fA-F]{4}|\\x[0-9a-fA-F]{2}')


def _decode_unicode_escapes(s):
    return _rust_bridge.call('decode_unicode_escapes', {'text': s})


def _find_closest_match(content, search, threshold=0.6):
    return _rust_bridge.call('find_closest_match', {
        'content': content,
        'search': search,
        'threshold': float(threshold),
    })


def _describe_duplicate_matches(content, search, context=1, max_show=5):
    return _rust_bridge.call('describe_duplicate_matches', {
        'content': content,
        'search': search,
        'context': int(context),
        'max_show': int(max_show),
    })


def _uniform_indent_offset(search_lines, content_lines, *, decode=False):
    res = _rust_bridge.call('uniform_indent_offset', {
        'search_lines': list(search_lines),
        'content_lines': list(content_lines),
        'decode': bool(decode),
    })
    return None if res is None else (res[0], res[1])


def _reindent_block(lines, *, from_prefix, to_prefix):
    return _rust_bridge.call('reindent_block', {
        'lines': list(lines),
        'from_prefix': from_prefix,
        'to_prefix': to_prefix,
    })


def _touch_for_vscode(filepath):
    """Bump mtime to ensure VS Code's file watcher picks up external writes."""
    try:
        st = os.stat(filepath)
        new_mtime = st.st_mtime + 0.000001
        os.utime(filepath, (st.st_atime, new_mtime))
    except OSError as e:
        logger.debug('[WriteTools] Failed to bump mtime for VS Code watcher on %s: %s', filepath, e)
