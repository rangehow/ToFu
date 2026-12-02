"""lib/mcp/updates.py — Upstream version checks + one-click updates for MCP servers."""

from __future__ import annotations

import asyncio
from typing import Any

from lib.error_envelope import BadRequest
from lib.http_transport.client import async_http_get
from lib.log import get_logger
from lib.tool_results import _rust_bridge
from lib.ttl_cache import TTLCache

logger = get_logger(__name__)


class MCPServerNotFound(LookupError):
    """The named server is absent from the owner's MCP configuration."""


_PYPI_JSON_URL = 'https://pypi.org/pypi/{package}/json'
_NPM_LATEST_URL = 'https://registry.npmjs.org/{package}/latest'
_LATEST_CACHE = TTLCache(ttl=3600, max_size=256, name='mcp_upstream_latest')
_FETCH_TIMEOUT = 10.0


class PackageRef(dict):
    """A parsed launch spec: where to check + where to rewrite."""


def _parse_version(value: str) -> tuple[tuple[int, ...], tuple[int, int]] | None:
    parsed = _rust_bridge.call('mcp_parse_version_valid', {'value': str(value or '')})
    if parsed is None:
        return None
    parts, (rank, num) = parsed
    return (tuple(int(p) for p in parts), (int(rank), int(num)))


def compare_versions(a: str, b: str) -> int | None:
    """Compare two version strings: -1/0/1, or None when unparseable."""
    return _rust_bridge.call('mcp_compare_versions', {'a': str(a or ''), 'b': str(b or '')})


def parse_package_ref(cfg: dict) -> tuple[PackageRef | None, str]:
    """Parse a stored server config into a :class:`PackageRef`."""
    if cfg is not None and not isinstance(cfg, dict):
        raise AttributeError(f'{type(cfg).__name__!r} object has no attribute \'get\'')
    res = _rust_bridge.call('mcp_parse_package_ref', {'cfg': cfg or {}}, strict=False)
    ref = res.get('ref')
    return (PackageRef(ref), '') if isinstance(ref, dict) else (None, str(res.get('reason') or ''))


async def fetch_latest_version(source: str, package: str,
                               *, refresh: bool = False) -> str:
    """Latest published version for an npm/PyPI package ('' on failure)."""
    key = (source, package)
    if refresh:
        _LATEST_CACHE.invalidate(key)
    cached = _LATEST_CACHE.get(key)
    if cached is not None:
        return cached

    if source == 'pypi':
        url = _PYPI_JSON_URL.format(package=package)
    elif source == 'npm':
        from urllib.parse import quote
        url = _NPM_LATEST_URL.format(package=quote(package, safe='@'))
    else:
        logger.warning('[MCP:Updates] unknown source %r for %s', source, package)
        return ''

    try:
        resp = await async_http_get(url, timeout=_FETCH_TIMEOUT)
        if resp.status_code != 200:
            logger.info('[MCP:Updates] %s lookup for %s → HTTP %s',
                        source, package, resp.status_code)
            return ''
        data = resp.json()
        if source == 'pypi':
            version = str((data.get('info') or {}).get('version') or '')
        else:
            version = str(data.get('version') or '')
    except Exception as e:
        logger.warning('[MCP:Updates] %s latest lookup failed for %s: %s',
                       source, package, e)
        return ''
    if not version or not _rust_bridge.call('mcp_parse_version_valid', {'value': version}):
        logger.warning('[MCP:Updates] %s lookup for %s returned bad version %r',
                       source, package, version[:80])
        return ''
    _LATEST_CACHE.set(key, version)
    logger.debug('[MCP:Updates] %s latest for %s = %s', source, package, version)
    return version


async def check_server_update(name: str, cfg: dict,
                              live_version: str = '') -> dict[str, Any]:
    """Update status for one configured server."""
    ref, reason = parse_package_ref(cfg)
    if ref is None:
        return {'updatable': False, 'reason': reason}
    latest = await fetch_latest_version(ref['source'], ref['package'])
    return dict(_rust_bridge.call('mcp_eval_server_update', {
        'ref': dict(ref),
        'latest': latest,
        'live_version': str(live_version or ''),
    }))


async def check_all_updates(*, user_id) -> dict[str, dict[str, Any]]:
    """Check every configured server; failures are per-server, never fatal."""
    from lib.mcp import get_bridge
    from lib.mcp.config import load_mcp_config

    config = load_mcp_config(user_id=user_id)
    live_versions: dict[str, str] = {}
    try:
        for info in get_bridge(user_id).list_servers():
            version = info.get('server_version') or ''
            if version:
                live_versions[info['name']] = version
    except Exception as e:
        logger.warning('[MCP:Updates] live version harvest failed: %s', e)

    async def _one(name: str, cfg: dict) -> tuple[str, dict[str, Any]]:
        try:
            return name, await check_server_update(
                name, cfg, live_versions.get(name, ''))
        except Exception as e:
            logger.warning('[MCP:Updates] check failed for %s: %s', name, e)
            return name, {'updatable': False, 'reason': 'check-error'}

    pairs = await asyncio.gather(
        *[_one(name, cfg) for name, cfg in config.items()])
    return dict(pairs)


def build_updated_args(cfg: dict, ref: PackageRef, latest: str) -> list[str]:
    """Rewrite the launch args so they pin ``latest``."""
    return list(_rust_bridge.call('mcp_build_updated_args', {
        'cfg': cfg or {},
        'ref': dict(ref),
        'latest': str(latest),
    }, strict=False))


async def apply_update(name: str, *, user_id) -> dict[str, Any]:
    """Pin the stored config to the latest upstream release + reconnect."""
    from lib.mcp import get_bridge
    from lib.mcp.config import load_mcp_config, patch_server

    config = load_mcp_config(user_id=user_id)
    cfg = config.get(name)
    if not isinstance(cfg, dict):
        raise MCPServerNotFound(name)
    ref, reason = parse_package_ref(cfg)
    if ref is None:
        raise BadRequest(reason, field='id')

    latest = await fetch_latest_version(ref['source'], ref['package'], refresh=True)
    if not latest:
        return {'updated': False, 'error': 'lookup-failed',
                'package': ref['package'], 'source': ref['source']}

    current = ref['current']
    if current:
        newer = compare_versions(latest, current)
        if not newer or newer <= 0:
            return {'updated': False, 'already_latest': True,
                    'version': current, 'latest': latest,
                    'package': ref['package'], 'source': ref['source']}

    new_args = build_updated_args(cfg, ref, latest)
    if patch_server(name, {'args': new_args}, user_id=user_id) is None:
        raise MCPServerNotFound(name)
    logger.info('[MCP:Updates] %s: %s %s → %s (args rewritten, env preserved)',
                name, ref['package'], current or '(floating)', latest)

    result: dict[str, Any] = {
        'updated': True, 'version': latest, 'previous': current,
        'package': ref['package'], 'source': ref['source'],
        'reconnected': False,
    }
    if not cfg.get('enabled', True):
        return result

    bridge = get_bridge(user_id)
    connected = {s['name'] for s in bridge.list_servers()}
    if name in connected:
        try:
            bridge._disconnect_one(name, forget=True)
        except Exception as e:
            logger.warning('[MCP:Updates] pre-update disconnect %s failed: %s', name, e)
    refreshed = load_mcp_config(user_id=user_id).get(name, {})
    tools = bridge.connect_server(name, refreshed)
    result['reconnected'] = True
    result['tools_count'] = len(tools)
    result['tool_names'] = [t if isinstance(t, str) else t.name for t in tools]
    logger.info('[MCP:Updates] %s reconnected on v%s with %d tools',
                name, latest, len(tools))
    return result


__all__ = [
    'MCPServerNotFound', 'PackageRef', 'parse_package_ref', 'compare_versions',
    'fetch_latest_version', 'check_server_update', 'check_all_updates',
    'build_updated_args', 'apply_update',
]
