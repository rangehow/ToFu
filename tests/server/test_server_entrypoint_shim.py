"""The retained ``server.py`` file is an exec shim, not a Python backend.

The production process is ``tofu-server serve``. These tests pin the shim's
retirement contract: argv translation, a clean ``execv`` in the same PID, no
Python application import, and a loud refusal for TLS options the Rust
composition does not implement.
"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys

import pytest

import server

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]


def _run_shim(args, tmp_path: Path, extra_env=None):
    binary = tmp_path / 'tofu-server'
    binary.write_text(
        '#!/usr/bin/env python3\n'
        'import sys\n'
        'print("EXEC", sys.argv[1:])\n',
        encoding='utf-8',
    )
    binary.chmod(0o755)
    env = {key: value for key, value in os.environ.items()
           if key not in ('PORT', 'BIND_HOST', 'TOFU_SERVER_BINARY')}
    env['TOFU_SERVER_BINARY'] = str(binary)
    env.update(extra_env or {})
    return subprocess.run(
        [sys.executable, str(ROOT / 'server.py'), *args],
        cwd=ROOT, env=env, capture_output=True, text=True, timeout=20)


def test_retired_module_has_no_application_import():
    source = (ROOT / 'server.py').read_text(encoding='utf-8')
    for forbidden in (
        'create_production_app', 'from lib.', 'import lib.', 'server_assembly',
        'hypercorn', 'quart', 'asgi',
    ):
        assert forbidden not in source, forbidden
    assert 'os.execv' in source


def test_version_and_help_do_not_exec_a_server():
    version = subprocess.run(
        [sys.executable, str(ROOT / 'server.py'), '--version'],
        cwd=ROOT, capture_output=True, text=True, timeout=10)
    assert version.returncode == 0
    assert version.stdout.startswith('Tofu ')
    help_result = subprocess.run(
        [sys.executable, str(ROOT / 'server.py'), '--help'],
        cwd=ROOT, capture_output=True, text=True, timeout=10)
    assert help_result.returncode == 0
    assert 'tofu-server' in help_result.stdout
    assert 'execs the compiled binary' in help_result.stdout


def test_legacy_spelling_is_translated_and_execs_the_rust_binary(tmp_path: Path):
    result = _run_shim(
        ['--host', '127.0.0.1', '--port', '18432', '--no-tls'],
        tmp_path,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "EXEC ['serve', '--listen', '127.0.0.1:18432']"


def test_listen_override_wins(tmp_path: Path):
    result = _run_shim(['--listen', '127.0.0.1:0'], tmp_path)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "EXEC ['serve', '--listen', '127.0.0.1:0']"


def test_tls_options_are_refused_not_downgraded(tmp_path: Path):
    result = _run_shim(['--certfile', 'cert.pem'], tmp_path)
    assert result.returncode == 2
    assert 'plaintext HTTP only' in result.stderr


def test_missing_binary_fails_closed_with_the_build_hint(tmp_path: Path):
    env = {key: value for key, value in os.environ.items()
           if key != 'TOFU_SERVER_BINARY'}
    env['TOFU_SERVER_BINARY'] = str(tmp_path / 'missing')
    result = subprocess.run(
        [sys.executable, str(ROOT / 'server.py')],
        cwd=ROOT, env=env, capture_output=True, text=True, timeout=10)
    assert result.returncode == 2
    assert 'packages/tofu-server/Cargo.toml' in result.stderr


def test_argv_translation_is_pure_and_matches_the_rust_contract():
    assert server.server_argv(
        ['--port', '16000'], {'BIND_HOST': '0.0.0.0'}) == [
            'serve', '--listen', '0.0.0.0:16000']
    assert server.server_argv(
        [], {'BIND_HOST': '127.0.0.1', 'PORT': '17000'}) == [
            'serve', '--listen', '127.0.0.1:17000']
    with pytest.raises(ValueError, match='plaintext HTTP only'):
        server.server_argv(['--keyfile', 'key.pem'])
    with pytest.raises(ValueError, match='unsupported'):
        server.server_argv(['--serve'])
