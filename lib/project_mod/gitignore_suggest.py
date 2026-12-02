"""Gitignore suggestion registry — probe slow dirs on grep/find timeouts.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).
"""

from __future__ import annotations

import os
import threading
import time

from lib.log import audit_log, get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)

_PROBE_BUDGET_S = 5.0
_MIN_ENTRY_COUNT = 1000
_MAX_SUGGESTIONS_PER_BASE = 5
_MAX_BASES = 128
_SUGGESTION_TTL_S = 24 * 3600
_TOP_N = 2

_lock = threading.RLock()


class _RegistryProxy:
    """Minimal view over the pure-Rust gitignore suggestion registry."""

    def clear(self) -> None:
        _rust_bridge.call('gitignore_reset')

    def _snap(self) -> dict[str, list[dict]]:
        return _rust_bridge.call('gitignore_registry_snapshot')

    def __len__(self) -> int:
        return len(self._snap())

    def __bool__(self) -> bool:
        return bool(self._snap())

    def __contains__(self, key: str) -> bool:
        return key in self._snap()

    def get(self, key: str, default=None):
        return self._snap().get(key, default)

    def keys(self):
        return self._snap().keys()

    def items(self):
        return self._snap().items()

    def values(self):
        return self._snap().values()


_registry = _RegistryProxy()


def _gitignore_dir_names(base: str) -> set[str]:
    return set(_rust_bridge.call('gitignore_dir_names', {'base': base}))


def _probe_top_dirs(base: str, already_ignored: set[str]) -> list[dict]:
    return _rust_bridge.call('gitignore_probe_top_dirs', {
        'base': base,
        'already_ignored': sorted(already_ignored),
    })


def record_timeout_and_probe(base: str, reason: str = 'grep_timeout') -> list[dict]:
    """Probe ``base`` after a timeout and update the suggestion registry."""
    if not base or not os.path.isdir(base):
        return []
    base = os.path.abspath(base)
    try:
        already = _gitignore_dir_names(base)
        candidates = _probe_top_dirs(base, already)
    except Exception as e:
        logger.warning('[GitignoreSuggest] probe failed for %s: %s', base, e, exc_info=True)
        return []

    now = float(time.time())
    with _lock:
        res = _rust_bridge.call('gitignore_record_candidates', {
            'base': base,
            'candidates': candidates,
            'reason': reason,
            'now': now,
            'max_bases': int(_MAX_BASES),
            'ttl_s': float(_SUGGESTION_TTL_S),
        })
    snapshot = res['snapshot']
    new_entries = int(res['new_entries'])
    if new_entries:
        logger.info('[GitignoreSuggest] probed %s: %d new suggestion(s), %d total (reason=%s)',
                    base, new_entries, len(snapshot), reason)
        audit_log('gitignore_suggestion_detected', base=base, reason=reason,
                  new_count=new_entries, suggestions=[s['dir'] for s in snapshot])
    return snapshot


def get_suggestions(base: str) -> list[dict]:
    """Return non-expired suggestions for ``base`` without probing."""
    if not base:
        return []
    base = os.path.abspath(base)
    now = float(time.time())
    with _lock:
        return _rust_bridge.call('gitignore_get_suggestions', {
            'base': base,
            'now': now,
            'ttl_s': float(_SUGGESTION_TTL_S),
        })


def format_footer(suggestions: list[dict]) -> str:
    """Render a short human/LLM-readable footer describing suggestions."""
    if not suggestions:
        return ''
    return _rust_bridge.call('gitignore_format_footer', {'suggestions': list(suggestions)})


def _dismiss_one(base: str, dirs: list[str]) -> int:
    with _lock:
        return int(_rust_bridge.call('gitignore_dismiss', {
            'base': base,
            'dirs': list(dirs),
        }))


def dismiss_suggestions(base: str, dirs: list[str]) -> int:
    """Remove the named dirs from the suggestion registry (no .gitignore write)."""
    if not base or not dirs:
        return 0
    base = os.path.abspath(base)
    removed = _dismiss_one(base, dirs)
    if removed:
        audit_log('gitignore_suggestion_dismissed', base=base, dirs=list(dirs), removed=removed)
    return removed


def accept_suggestions(base: str, dirs: list[str]) -> dict:
    """Append the named dirs to ``base/.gitignore`` as a block, with a header."""
    if not base:
        return {'error': 'no base'}
    base = os.path.abspath(base)
    if not os.path.isdir(base):
        return {'error': f'not a directory: {base}'}

    already = _gitignore_dir_names(base)
    now = float(time.time())
    with _lock:
        plan = _rust_bridge.call('gitignore_plan_accept', {
            'base': base,
            'dirs': [d or '' for d in (dirs or [])],
            'now': now,
            'ttl_s': float(_SUGGESTION_TTL_S),
            'already_ignored': sorted(already),
        })
    valid = plan['valid']
    to_add = plan['to_add']
    skipped_existing = plan['skipped_existing']
    unknown = plan['unknown']

    if not valid:
        return {'added': [], 'skipped_existing': [], 'unknown': unknown}

    if to_add:
        gi_path = os.path.join(base, '.gitignore')
        try:
            existing = ''
            if os.path.isfile(gi_path):
                with open(gi_path, errors='replace') as f:
                    existing = f.read()
            trailing = '' if existing.endswith('\n') or not existing else '\n'
            header = f'\n# ── Auto-added by search_files timeout probe on {time.strftime("%Y-%m-%d")} ──\n'
            body = '\n'.join(f'{d}/' for d in to_add) + '\n'
            with open(gi_path, 'a') as f:
                if trailing:
                    f.write(trailing)
                f.write(header)
                f.write(body)
        except OSError as e:
            logger.error('[GitignoreSuggest] failed to write %s: %s', gi_path, e, exc_info=True)
            return {'error': f'write failed: {e}'}

        audit_log('gitignore_auto_added', base=base, added=to_add,
                  skipped_existing=skipped_existing)
        logger.info('[GitignoreSuggest] appended %d entries to %s/.gitignore: %s',
                    len(to_add), base, to_add)

    _dismiss_one(base, valid)
    return {
        'added': to_add,
        'skipped_existing': skipped_existing,
        'unknown': unknown,
    }
