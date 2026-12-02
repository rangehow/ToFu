"""Report-only post-edit checks for JSON/JSONC and C/C++ (Rust-backed).

All pure JSONC blanking, tolerant JSON parsing, compile_commands.json loading
and argument sanitization, C/C++ diagnostic classification, and warning
formatting execute in the pure-Rust `tofu-project` engine via `_rust_bridge`.
"""

import os
import shutil
import subprocess
from types import SimpleNamespace

from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)

_CHECK_MAX_CHARS = 2_000_000
_COMPILER_TIMEOUT_S = 5.0
_COMPILER_CACHE = {}


class _RustCcdbCacheProxy:
    def clear(self):
        _rust_bridge.call('pec_ccdb_clear', {})


_CCDB_CACHE = _RustCcdbCacheProxy()


def post_edit_check(rel_path, before_text, new_text, abs_path=None):
    """Return a report-only warning string, or '' when not applicable or not confident."""
    try:
        if os.environ.get('TOFU_EDIT_SYNTAX_GUARD', '1') == '0':
            return ''
        if not isinstance(rel_path, str) or not isinstance(new_text, str):
            return ''
        if len(new_text) > _CHECK_MAX_CHARS:
            return ''
        if rel_path.endswith(('.json', '.jsonc')):
            return _json_check(rel_path, before_text, new_text)
        if abs_path:
            return _c_compile_check(rel_path, before_text, new_text, abs_path)
        return ''
    except Exception:  # noqa: BLE001 — report-only path must never raise
        logger.debug('[PostEditCheck] checker failed for %s', rel_path, exc_info=True)
        return ''


def _blank_jsonc(text):
    return _rust_bridge.call('pec_blank_jsonc', {'text': text})


def _json_parses(text):
    res = _rust_bridge.call('pec_json_parses', {'text': text})
    err = res.get('error')
    if err is None:
        return bool(res.get('ok')), None
    return False, SimpleNamespace(
        lineno=int(err.get('lineno') or 0),
        colno=int(err.get('colno') or 0),
        msg=str(err.get('msg') or ''),
    )


def _json_check(rel_path, before_text, new_text):
    return _rust_bridge.call('pec_json_check', {
        'rel_path': rel_path,
        'before_text': before_text,
        'new_text': new_text,
    })


def _compiler_for(lang, preferred=None):
    key = (lang, preferred or '')
    if key in _COMPILER_CACHE:
        return _COMPILER_CACHE[key]
    names = ('cc', 'gcc', 'clang') if lang == 'c' else ('c++', 'g++', 'clang++')
    if preferred:
        names = (preferred,) + names
    path = None
    for name in names:
        path = shutil.which(name)
        if path:
            break
    if len(_COMPILER_CACHE) < 8:
        _COMPILER_CACHE[key] = path
    return path


def _ccdb_entry(abs_path):
    res = _rust_bridge.call('pec_ccdb_entry', {'abs_path': os.path.abspath(abs_path)})
    return tuple(res) if res is not None else None


def _ccdb_load(json_path):
    res = _rust_bridge.call('pec_ccdb_load', {'json_path': json_path})
    if res is None:
        return None
    return {k: (v[0], v[1]) for k, v in res.items()}


def _sanitize_db_args(args, directory, src_abs_norm):
    return _rust_bridge.call('pec_sanitize_db_args', {
        'args': list(args),
        'directory': directory,
        'src_abs_norm': src_abs_norm,
    })


def _classify_c_diagnostics(stderr, returncode):
    res = _rust_bridge.call('pec_classify_c_diagnostics', {
        'stderr': stderr or '',
        'returncode': int(returncode),
    })
    if res is None:
        return None
    return [(int(line), str(msg)) for line, msg in res]


def _run_syntax_only(compiler, extra_args, cwd, lang, text):
    cmd = [compiler, *extra_args, '-fsyntax-only', '-x', lang, '-']
    try:
        proc = subprocess.run(
            cmd, input=text, cwd=cwd or None, capture_output=True, text=True,
            errors='replace', timeout=_COMPILER_TIMEOUT_S)
    except (OSError, subprocess.TimeoutExpired) as e:
        logger.debug('[PostEditCheck] syntax-only run failed: %s', e)
        return None
    return _classify_c_diagnostics(proc.stderr or '', proc.returncode)


def _c_compile_check(rel_path, before_text, new_text, abs_path):
    lang = _c_language_for(rel_path)
    entry = _ccdb_entry(abs_path)
    preferred = None
    if entry is not None:
        _db_dir, db_args, _src = entry
        preferred = os.path.basename(db_args[0]) if db_args else None
        if lang is None and preferred:
            lang = 'c++' if '++' in preferred else 'c'
    if lang is None:
        return ''
    compiler = _compiler_for(lang, preferred=preferred)
    if not compiler:
        return ''
    extra_args, cwd = [], os.path.dirname(os.path.abspath(abs_path))
    if entry is not None:
        db_dir, db_args, src_abs_norm = entry
        sanitized = _sanitize_db_args(db_args, db_dir, src_abs_norm)
        if sanitized is None:
            return ''
        extra_args, cwd = sanitized, db_dir
    after = _run_syntax_only(compiler, extra_args, cwd, lang, new_text)
    if not after:
        return ''
    if before_text is None:
        return _format_c_warning(rel_path, compiler, after, is_new=True)
    if len(before_text) > _CHECK_MAX_CHARS:
        return ''
    before = _run_syntax_only(compiler, extra_args, cwd, lang, before_text)
    if before is None or before:
        return ''
    return _format_c_warning(rel_path, compiler, after, is_new=False)


def _c_language_for(rel_path):
    return _rust_bridge.call('pec_c_language_for', {'rel_path': rel_path})


def _format_c_warning(rel_path, compiler, diags, is_new):
    return _rust_bridge.call('pec_format_c_warning', {
        'rel_path': rel_path,
        'compiler': compiler,
        'diags': [[int(ln), str(msg)] for ln, msg in diags],
        'is_new': bool(is_new),
    })
