"""Lazy, fail-soft plugin discovery backed by Rust group/log policy."""
from __future__ import annotations

import threading

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
_ENTRY_POINT_GROUP, _STARTUP_GROUP = 'tofu.blueprints', 'tofu.startup'
_SHUTDOWN_GROUP, _TASK_RUNTIME_GROUP = 'tofu.shutdown', 'tofu.task_runtimes'
_TASK_RUNTIME_CACHE: tuple | None = None
_TASK_RUNTIME_CACHE_LOADER = None
_TASK_RUNTIME_CACHE_LOCK = threading.RLock()


def _log(kind: str, group: str, name: str, ok: bool, count: int = 0, error: str = '') -> None:
    rec = _tail_call('app.plugin_format_log', {
        'kind': kind, 'group': group, 'name': name, 'ok': ok, 'count': count, 'error': error,
    })
    logger.info('%s', rec['message']) if rec['level'] == 'info' else logger.warning('%s', rec['message'], exc_info=True)


def _plugin_entries(group, loader):
    try:
        try:
            return loader(group=group)
        except TypeError:
            return loader().get(group, [])
    except Exception as exc:
        logger.debug('[PluginRegistry] %s lookup failed: %s', group, exc)
        return None


def discover_blueprint_plugins() -> list:
    from importlib.metadata import entry_points
    group = _tail_call('app.plugin_plan', {'kind': 'blueprints'})['group']
    blueprints = []
    for entry in _plugin_entries(group, entry_points) or ():
        name = getattr(entry, 'name', '?')
        try:
            contributed = entry.load()() or []
            blueprints.extend(contributed)
            _log('blueprints', group, name, True, count=len(contributed))
        except Exception as exc:
            _log('blueprints', group, name, False, error=str(exc))
    return blueprints


def _run_hooks(app, group: str) -> int:
    from importlib.metadata import entry_points
    ran = 0
    for entry in _plugin_entries(group, entry_points) or ():
        name = getattr(entry, 'name', '?')
        try:
            entry.load()(app)
            ran += 1
            _log('hook', group, name, True)
        except Exception as exc:
            _log('hook', group, name, False, error=str(exc))
    return ran


def run_startup_hooks(app) -> int:
    return _run_hooks(app, _tail_call('app.plugin_plan', {'kind': 'startup'})['group'])


def run_shutdown_hooks(app) -> int:
    return _run_hooks(app, _tail_call('app.plugin_plan', {'kind': 'shutdown'})['group'])


def discover_task_runtime_plugins() -> list:
    from importlib.metadata import entry_points
    global _TASK_RUNTIME_CACHE, _TASK_RUNTIME_CACHE_LOADER
    with _TASK_RUNTIME_CACHE_LOCK:
        if _TASK_RUNTIME_CACHE is not None and _TASK_RUNTIME_CACHE_LOADER is entry_points:
            return list(_TASK_RUNTIME_CACHE)
        group = _tail_call('app.plugin_plan', {'kind': 'task_runtimes'})['group']
        entries = _plugin_entries(group, entry_points)
        if entries is None:
            return []
        runtimes = []
        for entry in entries:
            name = getattr(entry, 'name', '?')
            try:
                res = entry.load()()
                if res is None:
                    continue
                runtimes.extend(res if isinstance(res, (list, tuple)) else (res,))
                _log('task_runtimes', group, name, True)
            except Exception as exc:
                _log('task_runtimes', group, name, False, error=str(exc))
        _TASK_RUNTIME_CACHE, _TASK_RUNTIME_CACHE_LOADER = tuple(runtimes), entry_points
        return list(_TASK_RUNTIME_CACHE)


__all__ = ['discover_blueprint_plugins', 'discover_task_runtime_plugins', 'run_shutdown_hooks', 'run_startup_hooks']
