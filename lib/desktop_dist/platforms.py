"""lib/desktop_dist/platforms.py — platform detection and release-asset matching."""
from __future__ import annotations

from lib.log import get_logger
from lib.ttl_cache import TTLCache
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)
_PLATFORM_ASSETS_CACHE = None
_RELEASE_ASSET_CACHE = TTLCache(ttl=900, max_size=4)


def _update_repo() -> str:
    try:
        from lib.self_update import UPDATE_REPO
    except Exception as e:
        logger.debug('[DesktopDist] UPDATE_REPO unavailable: %s', e)
        return ''
    return UPDATE_REPO


def _desktop_download_url() -> str:
    repo = _update_repo()
    return f'https://github.com/{repo}/releases/latest' if repo else ''


def _platform_assets():
    import importlib.util
    from pathlib import Path

    global _PLATFORM_ASSETS_CACHE
    if _PLATFORM_ASSETS_CACHE is not None:
        return _PLATFORM_ASSETS_CACHE
    script = Path(__file__).resolve().parents[2] / 'scripts' / 'release_assets.py'
    try:
        spec = importlib.util.spec_from_file_location('_tofu_release_assets_route', script)
        if not spec or not spec.loader:
            raise ImportError(f'cannot load {script}')
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        _PLATFORM_ASSETS_CACHE = tuple(mod.PLATFORM_ASSETS)
    except Exception as e:
        logger.warning('[DesktopDist] release_assets.py unreadable: %s', e)
        _PLATFORM_ASSETS_CACHE = ()
    return _PLATFORM_ASSETS_CACHE


def _detect_os(user_agent: str) -> str:
    return _rust_call('desktop_dist_platforms_detect_os', {'user_agent': user_agent or ''})


def _detect_arch(user_agent: str, arch_hint: str) -> str:
    return _rust_call('desktop_dist_platforms_detect_arch',
                      {'user_agent': user_agent or '', 'arch_hint': arch_hint or ''})


def _platform_rows_for(os_key: str, arch: str = '') -> list:
    return [tuple(r) for r in _rust_call('desktop_dist_platforms_rows_for', {
        'rows': [list(r) for r in _platform_assets()],
        'os_key': os_key or '', 'arch': arch or '',
    })]


def _assets_from_checksums(text: str, repo: str, tag: str) -> list[dict]:
    return _rust_call('desktop_dist_platforms_assets_from_checksums',
                      {'text': text or '', 'repo': repo or '', 'tag': tag or ''})


def _release_from_tag_url(url: str) -> tuple[str, str]:
    res = _rust_call('desktop_dist_platforms_release_from_tag_url', {'url': url or ''})
    return res['canonical'], res['tag']


def _latest_release_assets() -> list[dict]:
    cached = _RELEASE_ASSET_CACHE.get('assets')
    if cached is not None:
        return cached
    rel = fetch_latest_release()
    rows = rel['assets'] if rel else []
    _RELEASE_ASSET_CACHE.set('assets', rows)
    return rows


def fetch_latest_release(timeout: float = 8.0) -> dict | None:
    repo = _update_repo()
    if not repo:
        return None
    from lib.http_transport.client import http_get, http_request
    try:
        latest = http_request('HEAD', f'https://github.com/{repo}/releases/latest', timeout=timeout)
        info = _rust_call('desktop_dist_platforms_release_from_tag_url', {'url': latest.url or ''})
        canonical, tag, sums_url = info['canonical'], info['tag'], info['sums_url']
        if latest.status_code != 200 or not tag:
            logger.warning('[DesktopDist] probe for %s ended at HTTP %s %s',
                           repo, latest.status_code, latest.url)
            return None
        sums = http_get(sums_url, timeout=timeout)
        if sums.status_code != 200:
            logger.warning('[DesktopDist] SHA256SUMS of %s %s returned HTTP %s',
                           canonical, tag, sums.status_code)
            return None
        return {'tag': tag, 'assets': _assets_from_checksums(sums.text, canonical, tag)}
    except Exception as e:
        logger.warning('[DesktopDist] latest-release probe failed: %s', e)
        return None


def _match_platform_assets(user_agent: str, arch_hint: str = '',
                           published: list | None = None) -> list[dict]:
    if not _update_repo() or not _platform_assets():
        return []
    os_key = _detect_os(user_agent)
    if not os_key:
        return []
    published = _latest_release_assets() if published is None else published
    if not published:
        return []
    arch = _detect_arch(user_agent, arch_hint)
    rows = [[_os, _arch, label, pattern, _min_bytes]
            for _os, _arch, label, pattern, _min_bytes in _platform_rows_for(os_key, arch)]
    return _rust_call('desktop_dist_platforms_match_assets', {'rows': rows, 'published': published})


__all__ = [
    '_update_repo', '_desktop_download_url', '_platform_assets',
    '_PLATFORM_ASSETS_CACHE', '_RELEASE_ASSET_CACHE',
    '_detect_os', '_detect_arch', '_platform_rows_for',
    '_assets_from_checksums', '_latest_release_assets',
    'fetch_latest_release', '_match_platform_assets',
]
