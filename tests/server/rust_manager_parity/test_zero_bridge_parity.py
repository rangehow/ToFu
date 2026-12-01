"""Zero-bridge black-box parity for bytecode cache, resource policy composition,
and bridge elimination against both Python and Rust managers.

Unlike ``test_runtime_replica_parity.py`` (which requires the host interpreter
to sit on a remote volume), every test here runs unconditionally on local
volumes by exercising forced bytecode caching (``TOFU_SERVER_PYTHON_CACHE=on``)
and launch-environment resource composition.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import signal
import sys

import pytest

from serverctl_pkg import python_bytecode_cache
from tests.server.rust_manager_parity.conftest import REPO, wait_for
from tests.server.rust_manager_parity.test_restart_parity import _launch

pytestmark = pytest.mark.api


def flock_holders(path: Path) -> set[int]:
    """PIDs holding a flock on ``path`` (``/proc/locks``)."""
    info = os.stat(path)
    device = f'{os.major(info.st_dev):02x}:{os.minor(info.st_dev):02x}:{info.st_ino}'
    holders = set()
    for line in Path('/proc/locks').read_text().splitlines():
        fields = line.split()
        if '->' in fields:
            continue
        if len(fields) >= 6 and fields[1] == 'FLOCK' and fields[5] == device:
            holders.add(int(fields[4]))
    return holders


@pytest.fixture
def prepare_project(tmp_path):
    cache = tmp_path / 'pycache-root'

    def prepare(project: Path) -> None:
        (project / '.env').write_text(
            f'TOFU_SERVER_PYTHON_CACHE=on\n'
            f'TOFU_SERVER_PYTHON_CACHE_DIR={cache}\n'
            f'TOFU_AGENT_WORKERS=24\n'
            f'LD_PRELOAD=/must-not-be-applied.so\n'
        )
    return prepare


def proc_environ(pid: int) -> dict[str, str]:
    """Full environment block passed by the manager to a live worker."""
    raw = Path(f'/proc/{pid}/environ').read_bytes()
    env: dict[str, str] = {}
    for entry in raw.split(b'\x00'):
        if not entry or b'=' not in entry:
            continue
        key, _, value = entry.partition(b'=')
        env[key.decode('utf-8', errors='replace')] = value.decode('utf-8', errors='replace')
    return env


def test_forced_bytecode_cache_lease_and_adoption_match_across_managers(manager, tmp_path):
    first = manager.start_serving()
    state = manager.state()
    cache = state['workerBytecodeCache']

    expected_ns = python_bytecode_cache._namespace_name(str(manager.project), sys.executable)
    assert cache['managed'] is True and cache['reason'] == 'forced', cache
    assert cache['namespace'] == expected_ns, (cache, expected_ns)

    namespace = Path(cache['cacheRoot']) / cache['namespace']
    worker = proc_environ(first['pid'])
    assert worker['PYTHONPYCACHEPREFIX'] == str(namespace / 'pycache')
    assert manager.process.pid in flock_holders(namespace / '.active.lock')

    # Verify resource policy composition parity on the same spawned worker.
    policy = json.loads((REPO / 'contracts/resource_policy_v1.json').read_text())
    assert worker['TOFU_RESOURCE_BUDGET_POLICY_VERSION'] == '2026-10-24.1'
    assert worker['TOFU_AGENT_WORKERS'] == '24'
    assert worker['MALLOC_ARENA_MAX'] == '8'
    assert worker['TOFU_MALLOC_ARENA_MAX'] == '8'
    assert 'TOFU_MAX_INFLIGHT_TASKS' not in worker
    assert 'TOFU_NUMERIC_THREADS' not in worker
    assert worker.get('LD_PRELOAD') != '/must-not-be-applied.so'
    automatic = set(worker['TOFU_RESOURCE_BUDGET_AUTOMATIC_DEFAULTS'].split(','))
    assert 'TOFU_AGENT_WORKERS' not in automatic
    assert 'TOFU_MALLOC_ARENA_MAX' in automatic
    for name, spec in policy['launch_settings'].items():
        if spec['class'] == 'fixed' and name != 'TOFU_AGENT_WORKERS':
            assert worker[name] == str(spec['defaults']['personal']), name

    # Replace the manager while the worker stays alive; successor must validate
    # the namespace and reacquire the shared lease on .active.lock.
    manager.process.send_signal(signal.SIGTERM)
    manager.process.wait(timeout=60)
    successor = _launch(
        manager.impl, manager.project, manager.port, manager.worker_port, os.getpid(), tmp_path,
    )
    try:
        current = successor.wait_serving()
        assert current['pid'] == first['pid']
        wait_for(
            lambda: successor.process.pid in flock_holders(namespace / '.active.lock'),
            'the successor manager to reacquire the bytecode cache lease',
        )
        code, stopped = successor.control('stop')
        assert code == 200 and stopped.get('ok') is True
        wait_for(
            lambda: successor.process.pid not in flock_holders(namespace / '.active.lock'),
            'the stopped worker bytecode lease to be released',
        )
    finally:
        if successor.process.poll() is None:
            successor.process.send_signal(signal.SIGTERM)
            successor.process.wait(timeout=60)


def test_manager_bridge_is_deleted():
    assert not (REPO / 'serverctl_pkg/manager_bridge.py').exists()
    assert not (REPO / 'packages/tofu-manager/src/bridge.rs').exists()
