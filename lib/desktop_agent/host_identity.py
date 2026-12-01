"""Desktop node — host identity delegated to Rust ``tofu-node host-identity``.

All OS-specific machine/container readers (``/etc/machine-id``,
``/proc/self/cgroup``, ``/proc/self/mountinfo``, macOS ``ioreg``, Windows
``MachineGuid``) and SHA-256 digest derivation live in
``packages/tofu-node/src/host_identity.rs``.

Entry points: ``identity()``, ``host_key()``, ``host_facts()``, ``phase0_host_key()``.
"""
from __future__ import annotations

import functools
import json
import subprocess
import sys

from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary, node_command


def _run_host_identity(
    *,
    binary=None,
    simulate_host=None,
    platform: str | None = None,
) -> dict:
    args = ['host-identity', '--json']
    if simulate_host is not None:
        machine, hostname, container = simulate_host
        args.extend(['--simulate-host', str(machine), str(hostname), str(container)])
    if platform is not None:
        args.extend(['--platform', str(platform)])
    cmd = node_command(*args, binary=binary)
    if cmd is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node '
            'or place tofu-node on PATH.'
        )
    kwargs = dict(
        capture_output=True,
        text=True,
        encoding='utf-8',
        errors='replace',
        timeout=10,
        check=False,
    )
    if sys.platform.startswith('win'):
        kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)
    proc = subprocess.run(cmd, **kwargs)
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip() or f'exit {proc.returncode}'
        raise RuntimeError(f'tofu-node host-identity failed: {detail}')
    return json.loads(proc.stdout)


@functools.lru_cache(maxsize=4)
def _cached_identity(resolved_binary: str) -> dict:
    return _run_host_identity(binary=resolved_binary)


def identity(*, binary=None, simulate_host=None, platform: str | None = None) -> dict:
    """Return this host's identity digest payload from Rust ``tofu-node``."""
    if simulate_host is not None or platform is not None:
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
    """The key of builds that did not yet include the container ID (migration)."""
    return str(identity()['phase0_host_key'])


def host_facts() -> dict:
    """Digests of the components of this host's identity (never the raw values)."""
    return dict(identity()['host_facts'])


def host_key() -> str:
    """A stable digest naming this host; never empty."""
    return str(identity()['host_key'])
