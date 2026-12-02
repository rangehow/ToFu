"""Bounded, on-demand discovery and verified installation from ClawHub (Rust-backed)."""

from __future__ import annotations

import atexit
from concurrent.futures import Future
from contextlib import contextmanager
from copy import deepcopy
import io
import json
import os
import sys
import threading
from typing import Any, Callable

from lib.identity import require_user_id
from lib.knowledge import _rust_bridge as _rb
from lib.log import get_logger
from lib.observability import InstrumentedThreadPoolExecutor
from lib.skills.installer import InstallerError, install_skill_package
from lib.ttl_cache import TTLCache

logger = get_logger(__name__)

_PROVIDER = 'clawhub'
_BASE_URL = 'https://clawhub.ai'
_SEARCH_URL = f'{_BASE_URL}/api/v1/search'
_VERIFY_URL_TEMPLATE = f'{_BASE_URL}/api/v1/skills/{{slug}}/verify'
_DOWNLOAD_URL = f'{_BASE_URL}/api/v1/download'
_RAW_SEARCH_LIMIT = 12
_SEARCH_JSON_MAX_BYTES = 512 * 1024
_VERIFY_JSON_MAX_BYTES = 2 * 1024 * 1024
_DOWNLOAD_MAX_BYTES = 50 * 1024 * 1024
_SEARCH_CACHE = TTLCache(300, max_size=64, name='skills_clawhub_search')
_VERIFY_CACHE = TTLCache(300, max_size=256, name='skills_clawhub_verify')
_FAILURE_CACHE = TTLCache(30, max_size=32, name='skills_clawhub_failures')
_VERIFY_IDLE_REUSE_HINT = 4
_executor_lock = threading.Lock()
_verify_executor: InstrumentedThreadPoolExecutor | None = None
_verify_batch_counts: dict[Any, int] = {}


def http_get(*args: Any, **kwargs: Any) -> Any:
    """Lazy HTTP transport wrapper preserving zero-HTTP startup boundaries."""
    from lib.http_transport.client import http_get as _http_get
    return _http_get(*args, **kwargs)


def _is_request_exception(exc: BaseException) -> bool:
    mod = sys.modules.get('requests')
    req_exc = getattr(mod, 'RequestException', None) if mod is not None else None
    return bool(req_exc is not None and isinstance(exc, req_exc))


class OnlineCatalogError(InstallerError):
    """Typed public-registry failure with a safe user-facing code."""

    def __init__(self, message: str, *, code: str, http_status: int = 502,
                 retry_after: int | None = None):
        super().__init__(message)
        self.code = code
        self.http_status = http_status
        self.retry_after = int(retry_after) if retry_after is not None else None


@contextmanager
def _executor_batch():
    """Lease one shared executor generation for a complete search batch."""
    global _verify_executor
    with _executor_lock:
        if _verify_executor is None:
            _verify_executor = InstrumentedThreadPoolExecutor(
                max_workers=_VERIFY_IDLE_REUSE_HINT, metric_pool='skill-online',
                thread_name_prefix='skill-online')
        executor = _verify_executor
        _verify_batch_counts[executor] = _verify_batch_counts.get(executor, 0) + 1
    try:
        yield executor
    finally:
        with _executor_lock:
            remaining = _verify_batch_counts[executor] - 1
            if remaining:
                _verify_batch_counts[executor] = remaining
            else:
                _verify_batch_counts.pop(executor, None)
                executor.shutdown(wait=True, cancel_futures=True)
                if _verify_executor is executor:
                    _verify_executor = None


def online_catalog_executor_snapshot() -> dict[str, bool | int]:
    with _executor_lock:
        executor = _verify_executor
        threads = tuple(getattr(executor, '_threads', ()))
        return {
            'maxWorkers': max(_VERIFY_IDLE_REUSE_HINT, len(threads)),
            'activeBatches': _verify_batch_counts.get(executor, 0),
            'executorActive': executor is not None,
            'residentThreads': sum(t.is_alive() for t in threads),
        }


def close_online_catalog() -> None:
    global _verify_executor
    with _executor_lock:
        executor, _verify_executor = _verify_executor, None
    if executor is not None:
        executor.shutdown(wait=False, cancel_futures=True)


atexit.register(close_online_catalog)


def _online_enabled() -> bool:
    return str(os.environ.get('TOFU_SKILLS_ONLINE_DISCOVERY', '1')).strip().lower() not in {
        '0', 'false', 'no', 'off'}


def build_clawhub_catalog_id(owner: str, slug: str) -> str:
    return str(_rb.call('skills_online_build_catalog_id', {'owner': owner, 'slug': slug}, sanitize=True))


def parse_clawhub_catalog_id(catalog_id: str) -> tuple[str, str] | None:
    res = _rb.call('skills_online_parse_catalog_id', {'catalog_id': catalog_id}, sanitize=True)
    return (res[0], res[1]) if res is not None else None


def _fetch_bytes(url: str, *, params: dict[str, object] | None, getter: Callable[..., Any],
                 host_kind: str, timeout: int, max_bytes: int, accept: str) -> tuple[bytes, str]:
    if not _rb.call('skills_online_approved_url', {'url': url, 'host_kind': host_kind}):
        raise OnlineCatalogError('Online skill source URL was rejected.',
                                 code='online_source_rejected', http_status=409)
    response = None
    try:
        response = getter(url, params=params, timeout=timeout, stream=True, headers={'Accept': accept})
        headers = getattr(response, 'headers', None) or {}
        checked = _rb.call('skills_online_check_fetch_response', {
            'url': url, 'final_url': str(getattr(response, 'url', '') or url),
            'host_kind': host_kind, 'status_code': int(getattr(response, 'status_code', 200) or 200),
            'retry_after_header': str(headers.get('Retry-After') or '') or None,
            'content_length': str(headers.get('Content-Length') or '') or None,
            'content_type': str(headers.get('Content-Type') or ''), 'max_bytes': max_bytes,
        })
        response.raise_for_status()
        buf, total = io.BytesIO(), 0
        iterator = getattr(response, 'iter_content', None)
        chunks = iterator(chunk_size=64 * 1024) if callable(iterator) else (
            bytes(getattr(response, 'content', b'') or b''),)
        for chunk in chunks:
            if not chunk:
                continue
            total += len(chunk)
            if total > max_bytes:
                raise OnlineCatalogError('Online skill response exceeded the product byte budget.',
                                         code='online_response_too_large', http_status=413)
            buf.write(chunk)
        if total == 0:
            raise OnlineCatalogError('The online skill registry returned an empty response.',
                                     code='online_empty_response', http_status=502)
        return buf.getvalue(), str(checked['content_type'])
    except OnlineCatalogError:
        raise
    except Exception as exc:
        if _is_request_exception(exc):
            raise OnlineCatalogError('The online skill registry is temporarily unavailable.',
                                     code='online_unavailable', http_status=502) from exc
        if isinstance(exc, (OSError, TypeError, ValueError)):
            raise OnlineCatalogError('The online skill registry returned an invalid response.',
                                     code='online_invalid_response', http_status=502) from exc
        raise
    finally:
        close = getattr(response, 'close', None)
        if callable(close):
            close()


def _fetch_json(url: str, *, params: dict[str, object] | None, getter: Callable[..., Any],
                max_bytes: int, timeout: int) -> dict[str, Any]:
    data, _ = _fetch_bytes(url, params=params, getter=getter, host_kind='registry',
                           timeout=timeout, max_bytes=max_bytes, accept='application/json')
    try:
        parsed = json.loads(data.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError) as exc:
        raise OnlineCatalogError('The online skill registry returned invalid JSON.',
                                 code='online_invalid_json', http_status=502) from exc
    if not isinstance(parsed, dict):
        raise OnlineCatalogError('The online skill registry returned an invalid object.',
                                 code='online_invalid_json', http_status=502)
    return parsed


def _fetch_search_candidates(query: str, *, getter: Callable[..., Any]) -> list[dict[str, Any]]:
    payload = _fetch_json(
        _SEARCH_URL, params={'q': query, 'limit': _RAW_SEARCH_LIMIT, 'nonSuspiciousOnly': 'true'},
        getter=getter, max_bytes=_SEARCH_JSON_MAX_BYTES, timeout=8)
    return list(_rb.call('skills_online_validate_search_payload', {'body': payload}, sanitize=True))


def _fetch_verify_envelope(owner: str, slug: str, *, version: str | None,
                           getter: Callable[..., Any],
                           candidate: dict[str, Any] | None = None) -> dict[str, Any]:
    params: dict[str, object] = {'ownerHandle': owner}
    if version:
        _rb.call('skills_online_validate_verify_version', {'version': version})
        params['version'] = version
    else:
        params['tag'] = 'latest'
    payload = _fetch_json(_VERIFY_URL_TEMPLATE.format(slug=slug), params=params,
                          getter=getter, max_bytes=_VERIFY_JSON_MAX_BYTES, timeout=6)
    return dict(_rb.call('skills_online_validate_verify_envelope', {
        'owner': owner, 'slug': slug, 'requested_version': version,
        'envelope': payload, 'candidate': candidate,
    }, sanitize=True))


def _verify_batch_rows(executor, rows, *, getter):
    futures = []
    for row in rows:
        try:
            future = executor.submit(_verified_candidate, row, getter=getter, use_cache=True)
        except Exception as error:
            future = Future()
            future.set_exception(error)
        futures.append((row, future))
    verified = []
    for row, future in futures:
        try:
            verified.append(future.result())
        except Exception:
            verified.append(dict(row, source_revision='', verified=False, installable=False,
                                 unavailable_reason='Skill verification worker unavailable.',
                                 verification_error='catalog_unavailable', retry_after=None))
    return verified


def _verified_candidate(candidate: dict[str, Any], *, getter: Callable[..., Any],
                        use_cache: bool) -> dict[str, Any]:
    owner = str(candidate['publisher'])
    slug = str(candidate['catalog_id']).rsplit('.', 1)[-1]
    requested_version = str(candidate.get('source_revision') or '') or None
    cache_key = (owner, slug, requested_version or 'latest')
    sentinel = object()
    if use_cache:
        cached = _VERIFY_CACHE.get(cache_key, sentinel)
        if cached is sentinel:
            cached = _FAILURE_CACHE.get(('verify', *cache_key), sentinel)
        if cached is not sentinel:
            return deepcopy(cached)
    result = dict(candidate)
    try:
        result = _fetch_verify_envelope(
            owner, slug, version=requested_version, getter=getter, candidate=result)['candidate']
    except OnlineCatalogError as exc:
        result.update(source_revision='', verified=False, installable=False,
                      unavailable_reason=str(exc), verification_error=exc.code,
                      retry_after=exc.retry_after)
    if use_cache:
        (_VERIFY_CACHE.set(cache_key, deepcopy(result)) if result.get('verified')
         else _FAILURE_CACHE.set(('verify', *cache_key), deepcopy(result)))
    return result


def search_online_skills(query: str, *, limit: int = 5, include_unverified: bool = True,
                         http_get_fn: Callable[..., Any] | None = None) -> dict[str, Any]:
    """Search ClawHub only when called; return compact normalized metadata."""
    ql = _rb.call('skills_online_query_and_limit', {
        'query': query, 'limit': limit, 'online_enabled': _online_enabled(),
    }, sanitize=True)
    if ql['early'] is not None:
        return dict(ql['early'])
    normalized_query, result_limit = ql['query'], int(ql['limit'])
    getter, use_cache, cache_hit = http_get_fn or http_get, http_get_fn is None, False
    if use_cache:
        recent_failure = _FAILURE_CACHE.get(normalized_query)
        if recent_failure:
            return {'catalog': [], 'online': dict(recent_failure, cached=True)}
    try:
        sentinel = object()
        candidates = _SEARCH_CACHE.get(normalized_query, sentinel) if use_cache else sentinel
        if candidates is sentinel:
            candidates = _fetch_search_candidates(normalized_query, getter=getter)
            if use_cache:
                _SEARCH_CACHE.set(normalized_query, deepcopy(candidates))
        else:
            cache_hit, candidates = True, deepcopy(candidates)
        queries, raw_count = [normalized_query], len(candidates)
        filtered = _rb.call('skills_online_filter_candidates', {
            'query': normalized_query, 'candidates': candidates, 'include_fallbacks': True,
        }, sanitize=True)
        candidates, rejected_count = filtered['kept'], int(filtered['rejected_count'])
        if not candidates:
            for fallback in filtered['fallback_queries']:
                queries.append(fallback)
                extra = _SEARCH_CACHE.get(fallback, sentinel) if use_cache else sentinel
                if extra is sentinel:
                    extra = _fetch_search_candidates(fallback, getter=getter)
                    if use_cache:
                        _SEARCH_CACHE.set(fallback, deepcopy(extra))
                raw_count += len(extra)
                fb = _rb.call('skills_online_filter_candidates', {
                    'query': fallback, 'candidates': extra, 'include_fallbacks': False,
                }, sanitize=True)
                candidates = fb['kept']
                rejected_count += int(fb['rejected_count'])
                if candidates:
                    break
        verify_rows = candidates[:_RAW_SEARCH_LIMIT]
        if use_cache and len(verify_rows) > 1:
            with _executor_batch() as executor:
                verified_rows = _verify_batch_rows(executor, verify_rows, getter=getter)
        else:
            verified_rows = [_verified_candidate(r, getter=getter, use_cache=use_cache) for r in verify_rows]
        return dict(_rb.call('skills_online_summarize_search', {
            'query': normalized_query, 'queries': queries, 'raw_count': raw_count,
            'rejected_count': rejected_count, 'verify_attempted': len(verify_rows),
            'verified_rows': verified_rows, 'include_unverified': bool(include_unverified),
            'limit': result_limit, 'cache_hit': cache_hit,
        }, sanitize=True))
    except OnlineCatalogError as exc:
        logger.info('[SkillsOnline] search unavailable (%s): %s', exc.code, exc)
        status = {'provider': _PROVIDER, 'attempted': True, 'ok': False, 'cached': False,
                  'query': normalized_query, 'error': exc.code, 'retry_after': exc.retry_after,
                  'verified_count': 0}
        if use_cache:
            _FAILURE_CACHE.set(normalized_query, dict(status))
        return {'catalog': [], 'online': status}


def install_clawhub_skill(catalog_id: str, source_revision: str, *, owner_user_id: int,
                          project_path: str | None = None, scope: str = 'global',
                          overwrite: bool = False,
                          http_get_fn: Callable[..., Any] | None = None) -> dict[str, Any]:
    """Install one exact ClawHub version after fresh verification."""
    owner_id = require_user_id(owner_user_id, context='ClawHub skill install')
    prep = _rb.call('skills_online_prepare_install', {
        'catalog_id': catalog_id, 'source_revision': source_revision,
        'scope': scope, 'project_path': project_path,
    }, sanitize=True)
    owner, slug, version = prep['owner'], prep['slug'], prep['version']
    getter = http_get_fn or http_get
    envelope = _fetch_verify_envelope(owner, slug, version=version, getter=getter)['envelope']
    extracted = _rb.call('skills_online_extract_manifest', {'envelope': envelope}, sanitize=True)
    data, content_type = _fetch_bytes(
        _DOWNLOAD_URL, params={'slug': slug, 'version': version}, getter=getter,
        host_kind='registry', timeout=60, max_bytes=_DOWNLOAD_MAX_BYTES,
        accept='application/zip, application/json')

    subdir, ignored_paths, upstream_rev, upstream_hash = None, set(), '', ''
    if data.startswith(b'PK\x03\x04') or content_type in {'application/zip', 'application/x-zip-compressed'}:
        ignored_paths, archive = set(extracted['hosted_ignored_paths']), data
    else:
        try:
            descriptor = json.loads(data.decode('utf-8'))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise OnlineCatalogError('ClawHub download was neither a zip nor a source handoff.',
                                     code='online_download_invalid', http_status=502) from exc
        if not isinstance(descriptor, dict):
            raise OnlineCatalogError('ClawHub source handoff was invalid.',
                                     code='online_download_invalid', http_status=502)
        handoff = _rb.call('skills_online_validate_github_handoff', {'body': descriptor}, sanitize=True)
        subdir, upstream_rev, upstream_hash = handoff['subdir'], handoff['commit'], handoff['content_hash']
        archive, archive_type = _fetch_bytes(
            handoff['archive_url'], params=None, getter=getter, host_kind='archive',
            timeout=60, max_bytes=_DOWNLOAD_MAX_BYTES, accept='application/zip')
        if not archive.startswith(b'PK\x03\x04') and archive_type not in {
                'application/zip', 'application/x-zip-compressed'}:
            raise OnlineCatalogError('ClawHub GitHub handoff did not return a zip archive.',
                                     code='online_download_invalid', http_status=502)
    try:
        result = install_skill_package(
            archive, scope=scope, project_path=project_path, owner_user_id=owner_id,
            overwrite=bool(overwrite), original_filename=f'{slug}-{version}.zip',
            catalog_id=prep['catalog_id'], subdir=subdir,
            expected_file_manifest=extracted['manifest'], ignored_archive_paths=ignored_paths,
            source_revision=version, source_registry=_PROVIDER, source_url=extracted['page_url'])
    except InstallerError as exc:
        raise OnlineCatalogError(str(exc), code='online_package_rejected', http_status=400) from exc
    return dict(_rb.call('skills_online_format_install_result', {
        'result': result, 'owner': owner, 'page_url': extracted['page_url'],
        'upstream_revision': upstream_rev, 'upstream_content_hash': upstream_hash,
        'envelope': envelope,
    }, sanitize=True))


__all__ = ['OnlineCatalogError', 'build_clawhub_catalog_id', 'close_online_catalog',
           'install_clawhub_skill', 'online_catalog_executor_snapshot',
           'parse_clawhub_catalog_id', 'search_online_skills']
