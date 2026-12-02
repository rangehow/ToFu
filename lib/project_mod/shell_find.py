"""Bounded GNU-order directory walk for the run_command ``find`` fast path.

Walk execution is backed by ``tofu-project-cli``
(``packages/tofu-project/src/shell_find_core.rs``).
"""

from __future__ import annotations

import os

from lib.project_mod import _rust_bridge


def _env_budget(name, default, minimum, maximum):
    try:
        value = int(os.environ.get(name, '') or default)
    except (TypeError, ValueError):
        value = default
    return max(minimum, min(maximum, value))


_SCAN_BUDGET = _env_budget(
    'TOFU_FIND_FASTPATH_SCAN_ENTRIES', 250_000, 100, 2_000_000)
_SCAN_DEADLINE_S = _env_budget(
    'TOFU_FIND_FASTPATH_DEADLINE_S', 30, 1, 120)


def _render_path(root_display, parts):
    if not parts:
        return root_display
    return root_display.rstrip('/') + '/' + '/'.join(parts)


def shell_find(base, root, patterns, *, case_sensitive, entry_type,
               max_depth, min_depth, limit):
    return _rust_bridge.call('shell_find_walk', {
        'base': str(base),
        'root': str(root),
        'patterns': list(patterns),
        'case_sensitive': bool(case_sensitive),
        'entry_type': str(entry_type),
        'max_depth': max_depth,
        'min_depth': int(min_depth),
        'limit': limit,
        'scan_budget': int(_SCAN_BUDGET),
        'deadline_s': int(_SCAN_DEADLINE_S),
    })


__all__ = ['shell_find']
