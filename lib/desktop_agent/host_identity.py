"""Desktop node — host identity & shared Rust ``tofu-node`` JSON CLI helper.

All OS-specific machine/container readers and SHA-256 digest derivation live in
``packages/tofu-node/src/host_identity.rs``.
"""
from __future__ import annotations

import functools
import json
import subprocess
import sys

from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary, node_command

# Test-only simulation override forwarded to ``tofu-node`` via ``--simulate-host`` / ``--platform``.
_SIMULATE_HOST: tuple[str, str, str] | None = None
_SIMULATE_PLATFORM: str | None = None


def _run_node_json(
    *args: str,
    stdin_obj=None,
    binary=None,
    timeout: float = 15,
    error_cls: type[Exception] = RuntimeError,
) -> dict:
    cmd = node_command(*args, binary=binary)
    if cmd is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node '
            'or place tofu-node on PATH.'
        )
    kwargs: dict = dict(
        capture_output=True, text=True, encoding='utf-8', errors='replace',
        timeout=timeout, check=False,
    )
    if stdin_obj is not None:
        kwargs['input'] = json.dumps(stdin_obj)
    if sys.platform.startswith('win'):
        kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)
    proc = subprocess.run(cmd, **kwargs)
    try:
        payload = json.loads(proc.stdout.strip()) if proc.stdout.strip() else {}
    except ValueError:
        payload = {}
    if proc.returncode != 0:
        msg = str(payload.get('error') or proc.stderr.strip() or f'exit {proc.returncode}')
        if payload.get('error_kind') == 'value':
            raise ValueError(msg)
        raise error_cls(msg)
    return payload


def _simulate_args(simulate_host=None, platform: str | None = None) -> list[str]:
    host = _SIMULATE_HOST if simulate_host is None else simulate_host
    plat = _SIMULATE_PLATFORM if platform is None else platform
    args: list[str] = []
    if host is not None:
        m, h, c = host
        args.extend(['--simulate-host', str(m), str(h), str(c)])
    if plat is not None:
        args.extend(['--platform', str(plat)])
    return args


def _run_host_identity(*, binary=None, simulate_host=None, platform: str | None = None) -> dict:
    return _run_node_json(
        'host-identity', '--json', *_simulate_args(simulate_host, platform),
        binary=binary, timeout=10,
    )


@functools.lru_cache(maxsize=4)
def _cached_identity(resolved_binary: str) -> dict:
    return _run_host_identity(binary=resolved_binary)


def identity(*, binary=None, simulate_host=None, platform: str | None = None) -> dict:
    """Return this host's identity digest payload from Rust ``tofu-node``."""
    if (simulate_host or _SIMULATE_HOST) is not None or (platform or _SIMULATE_PLATFORM) is not None:
        return _run_host_identity(binary=binary, simulate_host=simulate_host, platform=platform)
    resolved = node_binary(binary)
    if resolved is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node '
            'or place tofu-node on PATH.'
        )
    data = _cached_identity(resolved)
    return {**data, 'host_facts': dict(data['host_facts'])}


def phase0_host_key() -> str:
    return str(identity()['phase0_host_key'])


def host_facts() -> dict:
    return dict(identity()['host_facts'])


def host_key() -> str:
    return str(identity()['host_key'])
