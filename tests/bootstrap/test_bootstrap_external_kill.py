#!/usr/bin/env python3
"""Tests for Rust ``tofu bootstrap`` / ``bootstrap.py`` external-kill (SIGKILL)
and busy-port refusal contracts."""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys

import pytest

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]


def _discover_cargo() -> str | None:
    found = shutil.which('cargo')
    if found:
        return found
    for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo')):
        if home and (Path(home) / 'bin' / 'cargo').is_file():
            return str(Path(home) / 'bin' / 'cargo')
    return None


@pytest.fixture(scope='module')
def tofu_binary(tmp_path_factory) -> Path:
    from bootstrap_pkg.runtime import resolve_tofu_binary
    try:
        return Path(resolve_tofu_binary(ROOT))
    except RuntimeError:
        pass
    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-extkill-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=ROOT, check=True, env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    return target / 'debug' / 'tofu'


@pytest.fixture()
def boot():
    spec = importlib.util.spec_from_file_location('tofu_bootstrap', str(ROOT / 'bootstrap.py'))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


@pytest.mark.skipif(os.name == 'nt', reason='POSIX subprocess signal return codes')
@pytest.mark.parametrize('stop_signal', ['SIGINT', 'SIGTERM'])
def test_signalled_server_stop_never_enters_dependency_repair(
    tofu_binary: Path, tmp_path: Path, stop_signal: str,
):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(('127.0.0.1', 0))
        port = s.getsockname()[1]
    server = tmp_path / 'target' / 'release' / 'tofu-server'
    server.parent.mkdir(parents=True)
    server.write_text(
        f'#!/usr/bin/env python3\nimport os, signal\nos.kill(os.getpid(), signal.{stop_signal})\n'
    )
    server.chmod(0o755)
    (tmp_path / '.env').write_text(f'BIND_HOST=127.0.0.1\nPORT={port}\n')
    env = {k: v for k, v in os.environ.items() if k not in ('PORT', 'BIND_HOST')}
    res = subprocess.run(
        [str(tofu_binary), 'bootstrap', '--project', str(tmp_path), '--python', sys.executable],
        env=env, capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 0, res.stderr
    assert 'Entering dependency repair mode' not in res.stderr


def test_is_external_kill_signals(boot):
    assert boot._is_external_kill(-9) is True
    assert boot._is_external_kill(137) is True
    assert boot._is_external_kill(0) is False
    assert boot._is_external_kill(1) is False
    assert boot._is_external_kill(-15) is False
    assert boot._is_external_kill(143) is False


def test_neuter_sigkill_without_branch_would_repair(boot):
    assert not boot._is_import_or_package_error('')


def test_busy_configured_port_fails_without_start_or_implicit_shift(
    tofu_binary: Path, tmp_path: Path,
):
    (tmp_path / 'server.py').write_text('raise RuntimeError("busy endpoint reached server startup")\n')
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen()
        port = listener.getsockname()[1]
        (tmp_path / '.env').write_text(f'BIND_HOST=127.0.0.1\nPORT={port}\n')
        env = {k: v for k, v in os.environ.items() if k not in ('PORT', 'BIND_HOST')}
        res = subprocess.run(
            [str(tofu_binary), 'bootstrap', '--project', str(tmp_path), '--python', sys.executable],
            env=env, capture_output=True, text=True, timeout=15,
        )

    assert res.returncode == 1
    assert f'Cannot bind configured endpoint 127.0.0.1:{port}' in res.stderr
    assert 'Refusing to switch ports implicitly' in res.stderr
    assert 'serverctl.py doctor' in res.stderr
    assert 'change PORT explicitly' in res.stderr
    assert 'busy endpoint reached server startup' not in res.stderr
    assert 'auto-switched' not in res.stderr
