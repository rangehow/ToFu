"""Browser-assisted desktop transport via Rust ``tofu-node`` for SSO-fronted URLs."""
from __future__ import annotations

import json
import os
import re
import subprocess
import time

import pytest
import requests

from tests.support.tofu_node import node_command

pytestmark = [pytest.mark.unit, pytest.mark.serial]


def _start_rust_relay_pair(candidates: list[str], url: str, body: dict, *,
                           port_start: int = 15280, port_end: int = 15289):
    """Spawn ``tofu-node --relay-pair`` and wait until it logs its bound loopback port."""
    env = dict(os.environ, NO_PROXY='*', no_proxy='*')
    proc = subprocess.Popen(
        node_command('--relay-pair'),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding='utf-8',
        env=env,
    )
    assert proc.stdin is not None and proc.stderr is not None
    proc.stdin.write(json.dumps({
        'candidates': candidates,
        'url': url,
        'body': body,
        'port_start': port_start,
        'port_end': port_end,
    }))
    proc.stdin.close()

    port = 0
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        line = proc.stderr.readline()
        if not line:
            if proc.poll() is not None:
                break
            time.sleep(0.02)
            continue
        match = re.search(r'relay port (\d+)', line)
        if match:
            port = int(match.group(1))
            break
    if not port:
        proc.kill()
        out, err = proc.communicate(timeout=5)
        raise AssertionError(f'tofu-node --relay-pair did not report port: out={out!r} err={err!r}')
    return proc, f'http://127.0.0.1:{port}'


def _stop_proc(proc: subprocess.Popen) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def test_loopback_http_rejects_foreign_origin_and_refuses_attach():
    proc, base = _start_rust_relay_pair(
        ['https://abc-vscode.example.com/proxy/15000/'],
        'https://abc-vscode.example.com/proxy/15000/api/desktop/pair',
        {'code': 'abcdef'},
        port_start=15280,
        port_end=15289,
    )
    try:
        foreign = requests.get(base + '/v1/status', timeout=2,
                               headers={'Origin': 'https://evil.example'})
        assert foreign.status_code == 403
        foreign_attach = requests.post(base + '/v1/attach', timeout=2, data='{}',
                                       headers={'Origin': 'https://evil.example',
                                                'Content-Type': 'application/json'})
        assert foreign_attach.status_code == 403

        own = {'Origin': 'https://abc-vscode.example.com'}
        ok = requests.get(base + '/v1/status', timeout=2, headers=own)
        assert ok.status_code == 200
        assert ok.json()['kind'] == 'tofu-agent-browser-relay'
        assert ok.headers['Access-Control-Allow-Origin'] == 'https://abc-vscode.example.com'
        assert 'attached' not in ok.json()

        own_attach = requests.post(base + '/v1/attach', timeout=2, data='{}',
                                   headers={**own, 'Content-Type': 'application/json'})
        assert own_attach.status_code == 404
    finally:
        _stop_proc(proc)


def test_browser_round_trip_returns_response_shape_without_cookies():
    proc, base = _start_rust_relay_pair(
        ['https://abc-vscode.example.com/proxy/15000/'],
        'https://abc-vscode.example.com/proxy/15000/api/desktop/pair',
        {'code': 'abcdef', 'node_id': 'node-1'},
        port_start=15380,
        port_end=15389,
    )
    origin = {'Origin': 'https://abc-vscode.example.com'}
    try:
        assert requests.get(base + '/v1/status', headers=origin, timeout=2).ok
        job = None
        deadline = time.monotonic() + 10.0
        while job is None and time.monotonic() < deadline:
            take = requests.get(base + '/v1/take', headers=origin, timeout=15)
            if take.status_code == 200:
                job = take.json()
        assert job is not None
        assert job['url'] == 'https://abc-vscode.example.com/proxy/15000/api/desktop/pair'
        assert job['payload'] == {'code': 'abcdef', 'node_id': 'node-1'}
        assert 'Cookie' not in json.dumps(job)
        returned = requests.post(
            base + '/v1/result',
            headers={**origin, 'Content-Type': 'application/json'},
            json={'id': job['id'], 'status': 201, 'body': '{"token":"tok-1"}'},
            timeout=2,
        )
        assert returned.status_code == 200
        rc = proc.wait(timeout=10)
        stdout = proc.stdout.read() if proc.stdout is not None else ''
        stderr = proc.stderr.read() if proc.stderr is not None else ''
        assert rc == 0, stderr
        result = json.loads(stdout)
        assert result == {'status': 201, 'body': '{"token":"tok-1"}'}
    finally:
        _stop_proc(proc)
