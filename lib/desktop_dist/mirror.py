"""lib/desktop_dist/mirror.py — keep a local copy of published installers."""
from __future__ import annotations

import hashlib
import os
import threading
import time

from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call

from . import platforms, store

logger = get_logger(__name__)
_DEFAULT_MAX_AGE_S = int(os.environ.get('TOFU_DESKTOP_DIST_MAX_AGE_S', 6 * 3600))
_ERROR_RETRY_S = 60.0
_DOWNLOAD_MAX_BYTES = 2 * 1024 * 1024 * 1024
_DOWNLOAD_MAX_SECONDS = 30 * 60
_RELEASE_DIGEST_SOURCE = 'release-sha256sums'
_worker_lock = threading.Lock()
_worker: threading.Thread | None = None


def is_running() -> bool:
    t = _worker
    return bool(t and t.is_alive())


def stale(max_age_s: float = _DEFAULT_MAX_AGE_S) -> bool:
    return _rust_call('desktop_dist_mirror_stale', {
        'store_dir': store._store_dir(), 'behind_server': store.behind_server(),
        'max_age_s': max_age_s, 'error_retry_s': _ERROR_RETRY_S,
    })


def ensure_fresh(max_age_s: float = _DEFAULT_MAX_AGE_S, *, force: bool = False,
                 prefer: tuple[str, str] | None = None) -> bool:
    if not force and not stale(max_age_s):
        return is_running()
    global _worker
    with _worker_lock:
        if _worker and _worker.is_alive():
            return True
        _worker = threading.Thread(target=_refresh_safe, args=(prefer, max_age_s),
                                   name='desktop-dist-mirror', daemon=True)
        _worker.start()
    return True


def _refresh_safe(prefer: tuple[str, str] | None = None,
                  max_age_s: float = _DEFAULT_MAX_AGE_S) -> None:
    try:
        refresh_now(prefer=prefer, max_age_s=max_age_s)
    except Exception as e:
        logger.error('[DesktopDist] mirror refresh crashed: %s', e, exc_info=True)
        store.mark_refresh('', error=f'crash: {e}')


def _file_sha256(path: str) -> str:
    return _rust_call('desktop_dist_mirror_file_sha256', {'path': path})


def _release_sha256(asset: dict) -> str:
    return _rust_call('desktop_dist_mirror_release_sha256', {'asset': asset})


def refresh_now(prefer: tuple[str, str] | None = None,
                max_age_s: float = _DEFAULT_MAX_AGE_S) -> bool:
    rel = platforms.fetch_latest_release()
    if not rel:
        store.mark_refresh('', error='release probe failed')
        return False
    tag, store_dir = rel.get('tag') or '', store._store_dir()
    plan = _rust_call('desktop_dist_mirror_plan_refresh', {
        'store_dir': store_dir, 'tag': tag, 'assets': rel.get('assets') or [],
        'max_age_s': max_age_s,
        'platform_rows': [list(r) for r in platforms._platform_assets()],
        'prefer_rows': [list(r) for r in platforms._platform_rows_for(*prefer)] if prefer else [],
    })
    if plan['action'] == 'checked':
        store.mark_checked()
        return True
    if plan['action'] == 'no_matching_assets':
        store.mark_refresh(tag, error='release carried no matching assets')
        return False

    ok = True
    for item in plan['items']:
        act = item['action']
        if act in ('skip_built', 'skip_unchanged'):
            continue
        name = item['name']
        if act in ('unsafe', 'error'):
            ok = False
            logger.warning('[DesktopDist] download of %s failed: %s',
                           name, item.get('error') or 'unsafe release asset')
            continue
        dest = item['dest']
        try:
            if act == 'verify_local' and _file_sha256(dest) == item['expected_sha']:
                store.record_artifact(dict(item['cur'], release_sha256=item['expected_sha'],
                                           integrity_source=_RELEASE_DIGEST_SOURCE))
                continue
            size, sha = _download(item['url'], dest + '.part')
            entry = _rust_call('desktop_dist_mirror_finalize_download', {
                'part_path': dest + '.part', 'dest_path': dest, 'size': size, 'sha': sha,
                'expected_size': item['expected_size'], 'expected_sha': item['expected_sha'],
                'os': item['os'], 'arch': item['arch'], 'label': item['label'],
                'filename': name, 'tag': tag, 'release_digest_source': _RELEASE_DIGEST_SOURCE,
            })
        except Exception as e:
            ok = False
            logger.warning('[DesktopDist] download of %s failed: %s', name, e)
            try:
                if os.path.isfile(dest + '.part'):
                    os.remove(dest + '.part')
            except OSError as rm_err:
                logger.debug('[DesktopDist] .part cleanup failed: %s', rm_err)
            continue
        store.record_artifact(entry)
        logger.info('[DesktopDist] mirrored %s (%d bytes, sha256 %.12s)', name, size, sha)

    keep_res = _rust_call('desktop_dist_mirror_keep_set', {
        'store_dir': store_dir, 'wanted_names': plan['wanted_names'],
    })
    for stale_name in keep_res['kept_stale']:
        logger.warning('[DesktopDist] keeping stale %s — replacement missing', stale_name)
    store.remove_not_in(keep_res['keep'], sources=('mirrored',))
    store.mark_refresh(tag, error=None if ok else 'some assets failed')
    return ok


def _download(url: str, dest_part: str) -> tuple:
    from lib.http_transport.client import http_stream
    h, size, deadline = hashlib.sha256(), 0, time.monotonic() + _DOWNLOAD_MAX_SECONDS
    with http_stream('GET', url, timeout=60,
                     headers={'Accept': 'application/octet-stream'}) as resp:
        if resp.status_code != 200:
            raise RuntimeError(f'HTTP {resp.status_code} for {url}')
        with open(dest_part, 'wb') as f:
            for chunk in resp.iter_content(chunk_size=1024 * 1024):
                if not chunk:
                    continue
                if time.monotonic() >= deadline:
                    raise RuntimeError('installer download deadline exceeded')
                if size + len(chunk) > _DOWNLOAD_MAX_BYTES:
                    raise RuntimeError('installer download byte limit exceeded')
                f.write(chunk)
                h.update(chunk)
                size += len(chunk)
            f.flush()
            os.fsync(f.fileno())
    if size <= 0:
        raise RuntimeError(f'empty download from {url}')
    return size, h.hexdigest()


__all__ = ['ensure_fresh', 'refresh_now', 'stale', 'is_running']
