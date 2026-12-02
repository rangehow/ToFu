"""lib/memory/storage/_frontmatter.py — YAML/JSON frontmatter parse/build (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
import re

from lib.memory import _rust_bridge as _rb

_FM_RE = re.compile(r'^---\s*\n(.*?)\n---\s*\n', re.DOTALL)


def _copy_metadata_value(value):
    """Thaw cached metadata containers before they enter public records."""
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    if isinstance(value, (list, tuple)):
        return [_copy_metadata_value(item) for item in value]
    if isinstance(value, Mapping):
        return {key: _copy_metadata_value(item) for key, item in value.items()}
    return value


def _parse_frontmatter(text):
    res = _rb.call('frontmatter', {'action': 'parse', 'text': text})
    return res['meta'], res['body']


def _coerce_str_list(val):
    return _rb.call('frontmatter', {'action': 'coerce_str_list', 'val': _copy_metadata_value(val)})


def _extract_package_metadata(meta):
    return _rb.call('frontmatter', {
        'action': 'extract_package_metadata',
        'meta': _copy_metadata_value(meta) if isinstance(meta, Mapping) else None,
    })


def _json_object_line(value):
    return _rb.call('frontmatter', {'action': 'json_object_line', 'value': _copy_metadata_value(value)})


def _build_frontmatter(meta):
    return _rb.call('frontmatter', {'action': 'build', 'meta': _copy_metadata_value(meta)})
