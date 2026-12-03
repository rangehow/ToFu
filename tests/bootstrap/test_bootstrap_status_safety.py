"""Bounded bootstrap control-plane regressions exercising Rust ``tofu status-page``
and ``tofu bootstrap`` end-to-end; no installs or app services."""
from __future__ import annotations

import http.client
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import stat
import subprocess
import sys
import time

import pytest

from tofu_dotenv import parse_dotenv

pytestmark = pytest.mark.unit
REPO = Path(__file__).resolve().parents[2]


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
        return Path(resolve_tofu_binary(REPO))
    except RuntimeError:
        pass
    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-boot-status-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=REPO, check=True, env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    return target / 'debug' / 'tofu'


@pytest.fixture
def page(tofu_binary: Path, tmp_path: Path):
    proc = subprocess.Popen(
        [
            str(tofu_binary), 'status-page',
            '--project', str(tmp_path),
            '--host', '0.0.0.0',
            '--port', '0',
            '--skip-discovery',
            '--empty-templates',
            '--print-ready',
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert proc.stdout is not None
        ready_line = proc.stdout.readline()
        assert ready_line, f'status-page exited early: {proc.stderr.read() if proc.stderr else ""}'
        info = json.loads(ready_line)
        assert info['host'] == '127.0.0.1'
        yield proc, int(info['port']), tmp_path
    finally:
        if proc.poll() is None:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def request(port: int, body=None, headers=None, path='/bootstrap/save-config'):
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=2)
    supplied = {'Origin': f'http://127.0.0.1:{port}', 'Content-Type': 'application/json'}
    supplied.update(headers or {})
    conn.request('POST', path, json.dumps(body) if body is not None else '{}', supplied)
    response = conn.getresponse()
    result = response.status, response.read()
    conn.close()
    return result


@pytest.mark.parametrize('body', [
    [], {'api_key': 123}, {'api_key': 'a\nPORT=9'},
    {'api_key': 'a\rX=y'}, {'api_key': 'a\x00'}, {'api_key': 'a\u2028X=y'},
    {'api_key': 'a' * 4097}, {'api_key': '"quoted"'},
    {'api_key': 'ok', 'custom_model': 'yes'}, {'api_key': 'ok', 'port': 0},
    {'api_key': 'ok', 'base_url': 'http://localhost:65536/v1'},
    {'api_key': 'ok', 'base_url': 'file:///tmp/config'},
])
def test_invalid_fields_never_write(page, body):
    _proc, port, root = page
    assert request(port, body)[0] == 400
    assert not (root / '.env').exists()


@pytest.mark.parametrize('headers', [
    {'Host': 'evil.test'}, {'Origin': 'http://evil.test'},
    {'Origin': 'null'}, {'Sec-Fetch-Site': 'cross-site'},
])
def test_cross_origin_and_rebinding_are_denied(page, headers):
    _proc, port, root = page
    assert request(port, {'api_key': 'ok'}, headers)[0] == 403
    assert not (root / '.env').exists()


def test_body_limit_and_missing_origin(page):
    _proc, port, root = page
    assert request(port, {'api_key': 'x' * 20000})[0] == 413
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=2)
    conn.request('POST', '/bootstrap/save-config', '{}', {'Content-Type': 'application/json'})
    assert conn.getresponse().status == 403
    conn.close()
    assert not (root / '.env').exists()


def test_save_and_shutdown_with_active_sse(page):
    proc, port, root = page
    path = root / '.env'
    path.write_text('# keep\nOTHER="a=b # data"\nLLM_API_KEYS=old\nLLM_API_KEYS=older\nLAST=end')
    path.chmod(0o644)
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=2)
    conn.request('GET', '/bootstrap/events')
    response = conn.getresponse()
    assert response.status == 200
    code, payload = request(port, {'api_key': 'new', 'model': 'private'})
    assert code == 200 and json.loads(payload)['ok']
    text = path.read_text()
    assert '# keep\nOTHER="a=b # data"\n' in text
    assert parse_dotenv(text) == {
        'OTHER': 'a=b # data', 'LAST': 'end', 'LLM_API_KEYS': 'new', 'LLM_MODEL': 'private',
    }
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    start = time.monotonic()
    proc.send_signal(signal.SIGTERM)
    assert proc.wait(timeout=3) == 0
    assert time.monotonic() - start < 2
    conn.close()


def test_http_concurrency_has_a_hard_cap(page):
    proc, port, _ = page
    sockets = []
    try:
        for _ in range(12):
            sockets.append(socket.create_connection(('127.0.0.1', port), timeout=2))
        time.sleep(0.2)
        extra = socket.create_connection(('127.0.0.1', port), timeout=2)
        try:
            extra.settimeout(2)
            assert extra.recv(1) == b''
        finally:
            extra.close()
        proc.send_signal(signal.SIGTERM)
        assert proc.wait(timeout=3) == 0
    finally:
        for sock in sockets:
            sock.close()


def test_diagnostic_fallback_never_reconfigures_application_port(tofu_binary: Path, tmp_path: Path):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as blocker:
        blocker.bind(('127.0.0.1', 0))
        blocker.listen()
        busy_port = blocker.getsockname()[1]
        env = dict(os.environ, PORT=str(busy_port))
        proc = subprocess.Popen(
            [
                str(tofu_binary), 'status-page',
                '--project', str(tmp_path),
                '--host', '0.0.0.0',
                '--port', str(busy_port),
                '--skip-discovery',
                '--empty-templates',
                '--print-ready',
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc.stdout is not None
            info = json.loads(proc.stdout.readline())
            assert info['host'] == '127.0.0.1'
            assert info['port'] != busy_port
            assert busy_port < info['port'] <= busy_port + 20
            assert not (tmp_path / '.env').exists()
        finally:
            proc.send_signal(signal.SIGTERM)
            proc.wait(timeout=5)


@pytest.mark.parametrize('rc', [0, 130, 143])
def test_clean_exit_codes_return_zero_without_repair(tofu_binary: Path, tmp_path: Path, rc: int):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(('127.0.0.1', 0))
        free_port = s.getsockname()[1]
    server = tmp_path / 'target' / 'release' / 'tofu-server'
    server.parent.mkdir(parents=True)
    server.write_text(
        f'#!/usr/bin/env python3\nimport sys; sys.stderr.write("stopping\\n"); sys.exit({rc})\n'
    )
    server.chmod(0o755)
    (tmp_path / '.env').write_text(f'BIND_HOST=127.0.0.1\nPORT={free_port}\n')
    res = subprocess.run(
        [str(tofu_binary), 'bootstrap', '--project', str(tmp_path), '--python', sys.executable],
        env={k: v for k, v in os.environ.items() if k not in ('PORT', 'BIND_HOST')},
        capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 0, res.stderr
    assert 'Entering dependency repair mode' not in res.stderr
