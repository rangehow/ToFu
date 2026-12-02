#!/usr/bin/env python3
"""Sync canonical fileWatcher/search excludes into code-server User settings (pure-Rust backed)."""

import json
import os
import sys
import threading

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import audit_log, get_logger

logger = get_logger(__name__)

_BASE_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
_PROJECT_VSCODE_SETTINGS = os.path.join(_BASE_DIR, '.vscode', 'settings.json')

_USER_SETTINGS_CANDIDATES = [
    os.path.expanduser('~/.local/share/code-server/User/settings.json'),
    os.path.expanduser('~/.vscode-server/data/User/settings.json'),
    os.path.expanduser('~/.config/Code/User/settings.json'),
    os.path.expanduser('~/.config/Code - Insiders/User/settings.json'),
    os.path.expanduser('~/.config/VSCodium/User/settings.json'),
]

_SYNCED_KEYS = (
    'files.watcherExclude',
    'search.exclude',
    'python.analysis.exclude',
)

_MAX_ATTEMPTS = 1


def _strip_jsonc(text):
    """Remove JSONC line/block comments + trailing commas, string-aware."""
    return str(_rust_call('jsonc.strip', {'text': str(text), 'allow_single_quote': True}))


def _load_jsonc(path):
    """Load a JSONC file; return ``(data, raw_text)``."""
    with open(path, 'r', encoding='utf-8') as f:
        raw = f.read()
    try:
        return json.loads(raw), raw
    except json.JSONDecodeError as e:
        logger.debug('[CSExcludes] Direct json.loads failed for %s: %s — retrying as JSONC',
                     path, e)
    stripped = _strip_jsonc(raw)
    try:
        return json.loads(stripped), raw
    except json.JSONDecodeError as e:
        raise ValueError(
            'Could not parse %s as JSON or JSONC: %s' % (path, e)
        ) from e


def _merge_exclude_dict(existing, canonical):
    res = _rust_call('jsonc.merge_exclude_dict', {
        'existing': existing, 'canonical': canonical,
    }, sanitize=True, strict=False)
    return res['merged'], res['added']


def _merge_exclude_list(existing, canonical):
    res = _rust_call('jsonc.merge_exclude_list', {
        'existing': existing, 'canonical': canonical,
    }, sanitize=True, strict=False)
    return res['merged'], res['added']


def _compute_merge(user_settings, canonical_source):
    res = _rust_call('jsonc.compute_merge', {
        'user_settings': user_settings, 'canonical_source': canonical_source,
    }, sanitize=True, strict=False)
    return res['updated'], res['diff']


def _atomic_write(path, text):
    from lib.json_store import write_text_atomic
    write_text_atomic(path, text, fsync=False)


def sync_once():
    """Attempt to sync excludes into every existing User settings file."""
    summary = {
        'attempted': [],
        'updated': [],
        'unchanged': [],
        'errors': [],
        'added_by_path': {},
    }
    try:
        canonical, _ = _load_jsonc(_PROJECT_VSCODE_SETTINGS)
    except FileNotFoundError:
        logger.debug('[CSExcludes] Project .vscode/settings.json missing (%s) — '
                     'nothing to sync', _PROJECT_VSCODE_SETTINGS)
        return summary
    except ValueError as e:
        logger.warning('[CSExcludes] Could not parse canonical settings: %s', e)
        return summary

    if not any(k in canonical for k in _SYNCED_KEYS):
        logger.debug('[CSExcludes] Canonical settings has none of %s — skipping',
                     _SYNCED_KEYS)
        return summary

    for path in _USER_SETTINGS_CANDIDATES:
        if not os.path.exists(path):
            continue
        summary['attempted'].append(path)
        try:
            user_settings, _raw = _load_jsonc(path)
            if not isinstance(user_settings, dict):
                logger.warning('[CSExcludes] %s top-level is not an object — skipping',
                               path)
                continue
            updated, diff = _compute_merge(user_settings, canonical)
            if not diff:
                summary['unchanged'].append(path)
                logger.debug('[CSExcludes] %s already up-to-date', path)
                continue
            new_text = json.dumps(updated, indent=2, ensure_ascii=False) + '\n'
            _atomic_write(path, new_text)
            summary['updated'].append(path)
            summary['added_by_path'][path] = diff
            added_summary = ', '.join('%s+%d' % (k, len(v)) for k, v in diff.items())
            logger.info(
                '[CSExcludes] Updated %s (%s). Window reload (or browser '
                'refresh) required for code-server to re-read settings.',
                path, added_summary,
            )
            audit_log('code_server_excludes_synced', path=path, added=diff)
        except Exception as e:
            logger.warning('[CSExcludes] Failed to sync %s: %s', path, e,
                           exc_info=True)
            summary['errors'].append({'path': path, 'error': str(e)})

    if not summary['attempted']:
        logger.debug('[CSExcludes] No User settings files found in any of %d candidates — '
                     'nothing to sync', len(_USER_SETTINGS_CANDIDATES))
    return summary


_started = False
_start_lock = threading.Lock()


def start_code_server_excludes_sync():
    global _started
    with _start_lock:
        if _started:
            logger.debug('[CSExcludes] Already started — skipping')
            return
        _started = True

    def _run():
        try:
            sync_once()
        except Exception as e:
            logger.error('[CSExcludes] Unexpected error in sync thread: %s',
                         e, exc_info=True)

    threading.Thread(
        target=_run, daemon=True, name='code-server-excludes-sync',
    ).start()


if __name__ == '__main__':
    import pprint
    result = sync_once()
    pprint.pprint(result)
    sys.exit(0 if not result['errors'] else 1)
