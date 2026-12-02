"""lib/self_update/_version.py — version parsing and release/upstream discovery."""

from __future__ import annotations

import os
import subprocess
import threading
import time
from typing import Optional

import requests

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.http_transport.client import http_get
from lib.log import get_logger
from lib.self_update._config import UPDATE_REPO, _GIT_TIMEOUT, _TAGS_URL
from lib.self_update._git import UpdateUpstream, _run_git

logger = get_logger(__name__)
_UPDATE_CHECK_MIN_INTERVAL_S = 60.0
_failure_lock = threading.Lock()
_failure_state = {'ts': 0.0, 'error': None}


def _eval_backoff(now: float = 0.0, ts: float = 0.0, error=None) -> dict:
    raw = os.environ.get('TOFU_UPDATE_CHECK_MIN_INTERVAL_S', '60')
    res = _rust_call('su_eval_failure_backoff', {'raw_interval': raw, 'now': now, 'ts': ts, 'error': error}, sanitize=True)
    if res['invalid_interval']:
        logger.debug('[Update] invalid TOFU_UPDATE_CHECK_MIN_INTERVAL_S: %s', raw)
    return res


def _update_backoff_seconds() -> float:
    return float(_eval_backoff()['backoff'])


def _cached_failure(now: float):
    with _failure_lock:
        error, ts = _failure_state['error'], _failure_state['ts']
    if error is None:
        return None, 0.0
    res = _eval_backoff(now, ts, error)
    return (dict(error), float(res['age'])) if res['cached'] else (None, 0.0)


def _record_failure(error: dict) -> None:
    with _failure_lock:
        _failure_state.update({'ts': time.monotonic(), 'error': dict(error)})


def _clear_failure() -> None:
    with _failure_lock:
        _failure_state.update({'ts': 0.0, 'error': None})


def _is_proxy_tunnel_refusal(exc: BaseException) -> bool:
    return bool(_rust_call('su_classify_network_error', {
        'is_proxy_error': isinstance(exc, requests.exceptions.ProxyError), 'text': str(exc),
    })['is_proxy_tunnel_refusal'])


def _pool_failover_proxies() -> list:
    try:
        from lib.proxy import global_proxy_failover_urls
        return global_proxy_failover_urls()
    except Exception as e:
        logger.debug('[Update] proxy pool lookup unavailable: %s', e)
        return []


def _retry_after_proxy_refusal(headers: dict, first_exc: BaseException) -> tuple:
    plan = _rust_call('su_plan_proxy_failover', {
        'urls': list(_pool_failover_proxies()), 'first_exc_text': str(first_exc),
    })
    for url in plan['urls']:
        try:
            logger.info('[Update] proxy refused GitHub tags API (%s); failing over to next pool entry', plan['brief_exc'])
            return http_get(_TAGS_URL, timeout=15, headers=headers, proxies={'http': url, 'https': url}), None
        except Exception as e:
            logger.info('[Update] failover pool entry also failed: %s', str(e)[:160])
    if not plan['try_direct']:
        return None, plan['exhausted_error']
    logger.info('[Update] proxy refused GitHub tags API (%s); retrying without proxy', plan['direct_exc'])
    try:
        return http_get(_TAGS_URL, timeout=15, headers=headers, use_proxy=False), None
    except Exception as e2:
        logger.debug('_retry_after_proxy_refusal failure handled: %s', type(e2).__name__)
        return None, _rust_call('su_classify_network_error', {'is_proxy_error': False, 'text': str(e2)})['error']


def _parse_semver(tag: str) -> Optional[tuple]:
    parsed = _rust_call('su_parse_semver', {'tag': tag})
    return tuple(parsed) if parsed is not None else None


def current_version() -> str:
    try:
        from lib.version import __version__
        return __version__ or '0.0.0'
    except Exception as e:
        logger.warning('[Update] Could not read current version: %s', e)
        return '0.0.0'


def _fetch_latest_release_detailed() -> tuple:
    cached, age = _cached_failure(time.monotonic())
    if cached is not None:
        logger.debug('[Update] GitHub tags API check throttled after previous failure (%.0fs ago): %s', age, cached.get('detail', ''))
        return None, cached
    headers = {'Accept': 'application/vnd.github+json'}
    try:
        resp = http_get(_TAGS_URL, timeout=15, headers=headers)
    except Exception as e:
        cls = _rust_call('su_classify_network_error', {'is_proxy_error': isinstance(e, requests.exceptions.ProxyError), 'text': str(e)})
        resp, err = _retry_after_proxy_refusal(headers, e) if cls['is_proxy_tunnel_refusal'] else (None, cls['error'])
        if resp is None:
            _record_failure(err)
            logger.warning('[Update] Failed to reach GitHub tags API: %s', err['detail'])
            return None, err
    tags = None
    if resp.status_code == 200:
        try:
            tags = resp.json()
        except Exception as e:
            logger.warning('[Update] Could not parse GitHub tags JSON: %s', e)
            err = {'kind': 'parse', 'detail': str(e)[:300]}
            _record_failure(err)
            return None, err
    sel = _rust_call('su_select_latest_release_tag', {
        'status_code': resp.status_code, 'tags': tags, 'tags_url': _TAGS_URL, 'update_repo': UPDATE_REPO,
    }, sanitize=True)
    if sel['error'] is not None:
        if sel['log_kind'] == 'http_status':
            logger.warning('[Update] GitHub tags API returned %s for %s', resp.status_code, UPDATE_REPO)
        elif sel['log_kind'] == 'no_tags':
            logger.warning('[Update] No semver tags found for %s', UPDATE_REPO)
        _record_failure(sel['error'])
        return None, sel['error']
    _clear_failure()
    return sel['payload'], None


def _fetch_upstream_version_detailed(upstream: UpdateUpstream) -> tuple:
    cached, age = _cached_failure(time.monotonic())
    if cached is not None:
        logger.debug('[Update] upstream check throttled after previous failure (%.0fs ago): %s', age, cached.get('detail', ''))
        return None, cached
    base = {'remote': upstream.remote, 'branch': upstream.branch}

    def _eval(stage: str, **kw) -> dict:
        return _rust_call('su_eval_upstream_version', {**base, 'stage': stage, **kw})

    def _fail(err: dict) -> tuple:
        _record_failure(err)
        logger.warning('[Update] Upstream check of %s %s failed (%s): %s', upstream.remote, upstream.branch, err['kind'], err['detail'])
        return None, err

    try:
        fetched = _run_git(['-c', 'fetch.writeFetchHEAD=true', 'fetch', upstream.remote, upstream.branch], timeout=_GIT_TIMEOUT)
        ev = _eval('fetch', returncode=fetched.returncode, stdout=fetched.stdout, stderr=fetched.stderr)
        if not ev['ok']:
            return _fail(ev['error'])
        head = _run_git(['rev-parse', '--verify', 'FETCH_HEAD'])
        ev = _eval('rev_parse', returncode=head.returncode, stdout=head.stdout, stderr=head.stderr)
        if not ev['ok']:
            return _fail(ev['error'])
        commit = ev['commit']
        blob = _run_git(['cat-file', 'blob', f'{commit}:VERSION'])
    except (OSError, subprocess.SubprocessError) as e:
        return _fail(_eval('exception', exc_detail=str(e))['error'])
    ev = _eval('cat_file', returncode=blob.returncode, stdout=blob.stdout, commit=commit)
    if not ev['ok']:
        return _fail(ev['error'])
    _clear_failure()
    return ev['payload'], None


def fetch_latest_release() -> Optional[dict]:
    return _fetch_latest_release_detailed()[0]
