"""lib/tools/environment_capabilities.py — environment-capability snapshot (pure-Rust backed)."""

from __future__ import annotations

import importlib.util
import os
import threading
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from types import MappingProxyType
from typing import Any

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

SHELL = 'shell'
GIT = 'git'
PYTHON = 'python'
UV = 'uv'
NODE = 'node'
BROWSER = 'browser'
DEVICES = 'devices'
LAN_DISCOVERY = 'lan_discovery'

ENVIRONMENT_CAPABILITIES = (SHELL, GIT, PYTHON, UV, NODE, BROWSER, DEVICES, LAN_DISCOVERY)

REASON_NOT_INSTALLED = 'not_installed'
REASON_LOCAL_KERNEL = 'local_kernel'
REASON_LOOPBACK_BIND = 'loopback_bind'
REASON_DISABLED = 'disabled'
ENVIRONMENT_REASONS = (REASON_NOT_INSTALLED, REASON_LOCAL_KERNEL, REASON_LOOPBACK_BIND, REASON_DISABLED)

_EXECUTABLES = {
    GIT: ('git',),
    PYTHON: ('python' if os.name == 'nt' else 'python3',),
    UV: ('uv', 'uvx'),
    NODE: ('node', 'npx'),
}


@dataclass(frozen=True)
class EnvironmentSnapshot:
    """One observation of this kernel's capabilities."""

    revision: int
    local_kernel: bool
    unavailable: Mapping[str, str] = field(default_factory=lambda: MappingProxyType({}))

    def __post_init__(self) -> None:
        object.__setattr__(self, 'unavailable', MappingProxyType(dict(self.unavailable)))

    def __reduce__(self):
        return (EnvironmentSnapshot, (self.revision, self.local_kernel, dict(self.unavailable)))

    def available(self, capability: str) -> bool:
        return capability not in self.unavailable

    def missing(self, requirements: Iterable[str]) -> tuple[str, ...]:
        return tuple(_bridge.call(
            'env_caps_missing',
            {'requirements': list(requirements), 'unavailable': dict(self.unavailable)},
        ))

    def public_section(self) -> dict[str, Any]:
        return dict(_bridge.call(
            'env_caps_public_section',
            {'revision': self.revision, 'local_kernel': self.local_kernel,
             'unavailable': dict(self.unavailable)},
        ))


EVERY_CAPABILITY_AVAILABLE = EnvironmentSnapshot(revision=1, local_kernel=False)
ENVIRONMENT_SECTION_SCHEMA: dict[str, Any] = dict(_bridge.call('env_caps_section_schema', {}))


def probe_environment(environ: Mapping[str, str], *, local_kernel: bool) -> dict[str, str]:
    """Return ``{capability: reason}`` for every unavailable capability."""
    from lib.compat import get_command_shell_args
    from lib.tools.process_environment import apply_tool_paths, resolve_executable

    child = {k: v for k, v in environ.items() if isinstance(k, str) and isinstance(v, str)}
    apply_tool_paths(child)
    unavailable: dict[str, str] = {}
    if resolve_executable(get_command_shell_args('')[0], child) is None:
        unavailable[SHELL] = REASON_NOT_INSTALLED
    for capability, executables in _EXECUTABLES.items():
        if any(resolve_executable(name, child) is None for name in executables):
            unavailable[capability] = REASON_NOT_INSTALLED
    if not _playwright_browser_present():
        unavailable[BROWSER] = REASON_NOT_INSTALLED
    if local_kernel:
        unavailable[DEVICES] = REASON_LOCAL_KERNEL
        unavailable[LAN_DISCOVERY] = REASON_LOCAL_KERNEL
    else:
        from lib.desktop.pairing import lan_discovery_refusal
        refusal = lan_discovery_refusal(environ, bind_host=environ.get('_TOFU_RUNTIME_HOST') or '')
        if refusal:
            unavailable[LAN_DISCOVERY] = refusal
    return unavailable


def _playwright_browser_present() -> bool:
    if importlib.util.find_spec('playwright') is None:
        return False
    from chromium_env import chromium_binaries
    return bool(chromium_binaries(include_system=False))


_LOCK = threading.RLock()
_snapshot: EnvironmentSnapshot | None = None
_stale = False
_local_kernel = False
_stale_reason = ''


def _probe_locked(reason: str) -> EnvironmentSnapshot:
    global _snapshot, _stale, _stale_reason
    current = _snapshot
    _stale, _stale_reason = False, ''
    try:
        unavailable = probe_environment(os.environ, local_kernel=_local_kernel)
    except Exception:
        logger.warning('[Environment] probe failed (%s); keeping %s', reason,
                       'the previous snapshot' if current is not None else 'only the launch facts',
                       exc_info=True)
        if current is not None and current.local_kernel == _local_kernel:
            return current
        unavailable = ({DEVICES: REASON_LOCAL_KERNEL, LAN_DISCOVERY: REASON_LOCAL_KERNEL}
                       if _local_kernel else {})
    if (current is not None and current.local_kernel == _local_kernel
            and dict(current.unavailable) == unavailable):
        return current
    _snapshot = EnvironmentSnapshot(
        revision=(current.revision + 1) if current is not None else 1,
        local_kernel=_local_kernel, unavailable=unavailable,
    )
    logger.info('[Environment] snapshot r%d (%s): local_kernel=%s unavailable=%s',
                _snapshot.revision, reason, _local_kernel,
                ', '.join(f'{name}:{why}' for name, why in unavailable.items()) or 'none')
    return _snapshot


def environment_snapshot() -> EnvironmentSnapshot:
    with _LOCK:
        if _snapshot is None:
            return _probe_locked('first read')
        if _stale:
            return _probe_locked(_stale_reason or 'refresh')
        return _snapshot


def record_environment_launch_facts(app: Any) -> None:
    global _local_kernel, _stale, _stale_reason
    extensions = getattr(app, 'extensions', None) or {}
    local_kernel = bool(extensions.get('tofu_local_kernel'))
    with _LOCK:
        if local_kernel != _local_kernel:
            _local_kernel = local_kernel
            if _snapshot is not None:
                _stale, _stale_reason = True, 'launch facts'


def mark_environment_stale(reason: str) -> None:
    global _stale, _stale_reason
    with _LOCK:
        _stale, _stale_reason = True, reason


def refresh_environment_snapshot(reason: str) -> EnvironmentSnapshot:
    with _LOCK:
        return _probe_locked(reason)


def environment_unavailable_tool(
        name: str, snapshot: EnvironmentSnapshot | None = None) -> dict[str, Any] | None:
    from lib.tools.registry._spec import all_specs
    requirements: set[str] = set()
    for spec in all_specs():
        requirements.update(spec.environment_requirements_by_name.get(name, ()))
    if not requirements:
        return None
    current = snapshot if snapshot is not None else environment_snapshot()
    return _bridge.call(
        'env_caps_unavailable_tool',
        {
            'name': name, 'requirements': sorted(requirements),
            'local_kernel': current.local_kernel, 'unavailable': dict(current.unavailable),
        },
    )


def environment_search_availability(query: Any, namespace: Any,
                                    usable_tool_names: Iterable[str]) -> list[dict]:
    from lib.tools.registry._spec import all_specs
    snapshot = environment_snapshot()
    if not snapshot.unavailable:
        return []
    specs_payload = [
        {
            'key': spec.key, 'category': spec.category,
            'environment_requirements_by_name': {
                k: sorted(v) for k, v in spec.environment_requirements_by_name.items()
            },
        }
        for spec in all_specs()
        if spec.environment_requirements_by_name
    ]
    return list(_bridge.call(
        'env_caps_search_availability',
        {
            'specs': specs_payload, 'query': str(query or ''), 'namespace': str(namespace or ''),
            'usable_tool_names': [str(v) for v in (usable_tool_names or ())],
            'local_kernel': snapshot.local_kernel, 'unavailable': dict(snapshot.unavailable),
        },
        sanitize=True,
    ))
