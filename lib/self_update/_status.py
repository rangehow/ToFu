"""lib/self_update/_status.py — working-tree status and update check."""

from __future__ import annotations

import subprocess
import time

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.runtime.runtime_layout import (
    RUNTIME_STATE_PREFIXES as _RUNTIME_STATE_PREFIXES,
    is_runtime_state as _rl_is_runtime_state,
)
from lib.self_update._config import UPDATE_REPO, update_source_overrides
from lib.self_update._git import _remote_url, _run_git, git_available, resolve_update_upstream
from lib.self_update._version import (
    _fetch_latest_release_detailed, _fetch_upstream_version_detailed, current_version,
)

logger = get_logger(__name__)
_LATEST_RELEASE_TTL_S, _TREE_STATUS_TTL_S = 300.0, 30.0
_latest_release_cache: dict = {'at': 0.0, 'value': None, 'err': None}
_tree_status_cache: dict = {'at': 0.0, 'value': None}


def _facade(name, default):
    import lib.self_update as _pkg
    return getattr(_pkg, name, default)


def _is_runtime_state(path: str) -> bool:
    return _rl_is_runtime_state(path)


def working_tree_status() -> dict:
    try:
        cp = _run_git(['status', '--porcelain'])
    except (FileNotFoundError, subprocess.SubprocessError) as e:
        logger.warning('[Update] git status failed: %s', e)
        return {'clean': False, 'blocking': ['<git status unavailable>'], 'runtime': 0}
    return _rust_call('su_parse_working_tree_status', {
        'stdout': cp.stdout, 'runtime_prefixes': list(_RUNTIME_STATE_PREFIXES),
    })


def _is_official_github_url(url: str) -> bool:
    return bool(_rust_call('su_is_official_github_url', {'url': url, 'update_repo': UPDATE_REPO}))


def _fetch_latest_version_detailed(git_checkout: bool) -> tuple:
    if git_checkout and update_source_overrides().repo is None:
        upstream = resolve_update_upstream()
        url = _remote_url(upstream.remote)
        if not (url and _is_official_github_url(url)):
            return _fetch_upstream_version_detailed(upstream)
    return _facade('_fetch_latest_release_detailed', _fetch_latest_release_detailed)()


def _latest_release_cached(git_checkout: bool):
    now = time.monotonic()
    if now - _latest_release_cache['at'] < _LATEST_RELEASE_TTL_S:
        return _latest_release_cache['value'], _latest_release_cache['err']
    value, err = _fetch_latest_version_detailed(git_checkout)
    _latest_release_cache.update({'at': now, 'value': value, 'err': err})
    return value, err


def _working_tree_status_cached() -> dict:
    now = time.monotonic()
    if now - _tree_status_cache['at'] < _TREE_STATUS_TTL_S:
        return _tree_status_cache['value']
    value = _facade('working_tree_status', working_tree_status)()
    _tree_status_cache.update({'at': now, 'value': value})
    return value


def check_for_update(*, repository=None) -> dict:
    cur = _facade('current_version', current_version)()
    is_git = _facade('git_available', git_available)() if repository is None else git_available(repository)
    latest, err = _latest_release_cached(is_git)
    tree_status = _working_tree_status_cached() if (latest is not None and is_git) else None
    payload = _rust_call('su_build_check_payload', {
        'current': cur, 'git_available': is_git, 'repo': UPDATE_REPO,
        'latest': latest, 'error': err, 'tree_status': tree_status,
    }, sanitize=True)
    if latest is not None:
        logger.info('[Update] check: current=%s latest=%s available=%s git=%s dirty=%s',
                    cur, payload['latest'], payload['update_available'], payload['git_available'], payload['dirty'])
    return payload
