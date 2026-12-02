"""Translate a GNU grep argv to an equivalent ripgrep argv.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).
"""

from __future__ import annotations

import os
import shutil

from lib.project_mod import _rust_bridge

_RG_BIN_CACHE: dict[str, str] = {}


def _is_executable_file(path: str) -> bool:
    return os.path.isfile(path) and os.access(path, os.X_OK)


def rg_executable():
    """Absolute rg path, or None; honours the test override."""
    override = os.environ.get('TOFU_RG_EXECUTABLE', '').strip()
    if override:
        return override if _is_executable_file(override) else None
    cached = _RG_BIN_CACHE.get('bin')
    if cached and _is_executable_file(cached):
        return cached
    resolved = shutil.which('rg')
    if resolved:
        _RG_BIN_CACHE['bin'] = resolved
    else:
        _RG_BIN_CACHE.pop('bin', None)
    return resolved


def translate_bre_pattern(pattern):
    return _rust_bridge.call('translate_bre_pattern', {'pattern': pattern})


def translate_ere_pattern(pattern):
    return _rust_bridge.call('translate_ere_pattern', {'pattern': pattern})


def translate_grep_to_rg(program, argv, cwd, safe_excludes, *,
                         probe=None, max_probed_files=64):
    """Return an rg argv (binary included) equivalent to the GNU grep call."""
    if os.environ.get('TOFU_GREP_EXECUTABLE') or \
            os.environ.get('TOFU_GREP_FORCE_GNU') == '1':
        return None
    rg = rg_executable()
    if rg is None:
        return None
    argv_list = list(argv)
    excludes_list = list(safe_excludes)
    probed_kinds = None
    if probe is not None:
        parsed = _rust_bridge.call('grep_translate_parse_operands', {
            'rg': rg,
            'program': program,
            'argv': argv_list,
            'cwd': cwd,
            'safe_excludes': excludes_list,
        })
        if parsed is None:
            return None
        probed_kinds = {}
        probed_files = 0
        recursive = bool(parsed['recursive'])
        binary_text_mode = bool(parsed['binary_text_mode'])
        for resolved in parsed['resolved_operands']:
            kind = probe(resolved)
            probed_kinds[resolved] = kind
            if kind in ('missing', 'other'):
                return None
            if kind == 'dir':
                if not recursive:
                    return None
                continue
            probed_files += 1
            if probed_files > max_probed_files:
                return None
            if kind == 'binary' and not binary_text_mode:
                return None
    cmd = _rust_bridge.call('translate_grep_to_rg', {
        'rg': rg,
        'program': program,
        'argv': argv_list,
        'cwd': cwd,
        'safe_excludes': excludes_list,
        'probed_kinds': probed_kinds,
        'max_probed_files': int(max_probed_files),
    })
    return None if cmd is None else tuple(cmd)


__all__ = [
    'rg_executable',
    'translate_bre_pattern',
    'translate_ere_pattern',
    'translate_grep_to_rg',
]
