"""Recognize config-proven registry installs for the existing network owner.

Single-path Rust cutover backed by `packages/tofu-project/src/package_network.rs`.
"""
from __future__ import annotations

import os
import sys
from pathlib import Path

from lib.project_mod import _rust_bridge


def _absent(path):
    """A symlink, inaccessible path or non-file is not neutral configuration."""
    try:
        os.lstat(path)
    except (FileNotFoundError, NotADirectoryError):
        return True
    except OSError:
        return False
    return False


_DEFAULT_ABSENT = _absent


def prepare_package_registry(command, groups, child_env, *, cwd=None):
    """Return one known index or a handled/opaque installer with zero effects."""
    defer_config_check = _absent is not _DEFAULT_ABSENT
    serialized_groups = [
        [list(words), {str(k): str(v) for k, v in assignments.items()}]
        for words, assignments in groups
    ]
    res = _rust_bridge.call('prepare_package_registry', {
        'command': command or '',
        'groups': serialized_groups,
        'child_env': {str(k): str(v) for k, v in child_env.items()},
        'cwd': os.fspath(cwd) if cwd is not None else None,
        'platform': sys.platform,
        'defer_config_check': defer_config_check,
    })
    if not res['handled']:
        return False, '', ''
    if not res['kind']:
        return True, '', ''
    pending_paths = res.get('pending_absent_paths') or []
    if defer_config_check and pending_paths:
        if not all(_absent(Path(p)) for p in pending_paths):
            return True, '', ''
    return True, res['kind'], res['index_url']
