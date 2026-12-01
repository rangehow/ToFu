"""The Rust node program (``tofu-node`` / ``tofu node``, packages/tofu-node) for tests.

Responsibility: resolve a pre-built ``tofu-node`` binary (via
:func:`lib.desktop_wire.node_protocol.node_binary` — PATH or repo release build)
or build it once with ``cargo build --locked --offline`` into an isolated target
dir when cargo is installed, and expose a tiny loopback single-node test harness
(:class:`LoopbackNode`) for driving real ``tofu-node`` commands in Python tests.

Entry: :func:`node_binary`, :func:`node_command`, :class:`LoopbackNode`.
"""
from __future__ import annotations

import functools
import http.server
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import threading
import time
import uuid

import pytest

CHECKOUT = Path(__file__).resolve().parents[2]
MANIFEST = CHECKOUT / 'packages' / 'tofu-node' / 'Cargo.toml'


@functools.lru_cache(maxsize=1)
def _build() -> str:
    from lib.desktop_wire.node_protocol import node_binary as _discover
    existing = _discover()
    if existing:
        return existing
    cargo = shutil.which('cargo')
    if cargo is None:
        return ''
    completed = subprocess.run(
        [cargo, 'build', '--locked', '--offline', '--quiet',
         '--manifest-path', str(MANIFEST), '--bin', 'tofu-node',
         '--message-format', 'json-render-diagnostics'],
        cwd=str(CHECKOUT), capture_output=True, text=True, check=False)
    if completed.returncode != 0:
        raise RuntimeError('tofu-node build failed:\n' + completed.stderr[-4000:])
    for line in completed.stdout.splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if (message.get('reason') == 'compiler-artifact' and message.get('executable')
                and message.get('target', {}).get('name') == 'tofu-node'):
            return message['executable']
    raise RuntimeError('tofu-node build produced no tofu-node executable')


def node_binary() -> str:
    """Path of the built ``tofu-node`` binary; skips the test without cargo."""
    path = _build()
    if not path:
        pytest.skip('tofu-node binary and cargo are unavailable')
    assert os.access(path, os.X_OK), path
    return path


def node_command(*args: str) -> list[str]:
    """Argv to invoke the Rust node with ``args`` (supports ``tofu-node`` and ``tofu``)."""
    resolved = node_binary()
    if Path(resolved).stem.lower() == 'tofu':
        return [resolved, 'node', *args]
    return [resolved, *args]


class LoopbackNode:
    """One real Rust ``tofu-node`` child wired to an in-process loopback poll server."""

    def __init__(self, tmp_path: Path, *, share_roots=(), flags=('--allow-write', '--allow-exec'),
                 env_extra: dict[str, str] | None = None):
        self.tmp_path = Path(tmp_path)
        self.config_path = self.tmp_path / 'tofu-node-test.json'
        self.log_path = self.tmp_path / 'tofu-node-test.log'
        self.config_path.write_text(
            json.dumps({'share_roots': list(share_roots)}), encoding='utf-8')
        self.flags = tuple(flags)
        self.env_extra = dict(env_extra or {})
        self._lock = threading.Lock()
        self.polls: list[dict] = []
        self._pending: list[dict] = []
        self._results: dict[str, dict] = {}
        self._ready = threading.Event()
        self._agent_id = ''
        self._proc: subprocess.Popen | None = None
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    def start(self) -> 'LoopbackNode':
        harness = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):  # noqa: N802
                size = int(self.headers.get('Content-Length') or 0)
                body = json.loads(self.rfile.read(size) or b'{}')
                if self.path != '/api/desktop/poll':
                    self.send_response(404)
                    self.end_headers()
                    return
                with harness._lock:
                    harness.polls.append(body)
                    agent = body.get('agent') or {}
                    if agent.get('agent_id'):
                        harness._agent_id = str(agent['agent_id'])
                    for row in body.get('results') or []:
                        cid = row.get('id')
                        if cid:
                            harness._results[cid] = row
                    cmds = list(harness._pending)
                    harness._pending.clear()
                    harness._ready.set()
                now = time.time()
                payload = json.dumps({
                    'protocol_version': 3,
                    'server_time': now,
                    'commands': [
                        dict(cmd, target_agent_id=harness._agent_id,
                             expires_at=now + 60, deadline_enforced=False)
                        for cmd in cmds
                    ],
                }).encode('utf-8')
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        self._server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        url = f'http://127.0.0.1:{self._server.server_address[1]}'
        env = dict(os.environ, TOFU_DESKTOP_CONFIG=str(self.config_path),
                   NO_PROXY='*', no_proxy='*', **self.env_extra)
        with self.log_path.open('ab') as handle:
            self._proc = subprocess.Popen(
                node_command('--server', url, '--bridge-token', 'loopback-test-token',
                             '--poll-interval', '0.02', *self.flags),
                env=env, stdin=subprocess.DEVNULL, stdout=handle, stderr=subprocess.STDOUT,
                start_new_session=True)
        deadline = time.monotonic() + 15.0
        while not self._ready.is_set() and time.monotonic() < deadline:
            if self._proc.poll() is not None:
                raise RuntimeError('tofu-node exited early:\n' + self.log_path.read_text()[-2000:])
            time.sleep(0.02)
        assert self._ready.is_set(), 'tofu-node never polled:\n' + self.log_path.read_text()[-2000:]
        return self

    def call(self, cmd_type: str, params: dict, *, timeout: float = 15.0) -> dict:
        cid = uuid.uuid4().hex
        with self._lock:
            self._pending.append({'id': cid, 'type': cmd_type, 'params': dict(params)})
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self._lock:
                if cid in self._results:
                    row = self._results.pop(cid)
                    if row.get('error') is not None:
                        return {'error': row['error']}
                    return row.get('result')
            time.sleep(0.01)
        raise TimeoutError(f'tofu-node did not answer {cmd_type}:\n' + self.log_path.read_text()[-2000:])

    def stop(self) -> None:
        if self._proc is not None and self._proc.poll() is None:
            try:
                os.killpg(self._proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self._proc.wait(timeout=10)
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()

    def __enter__(self) -> 'LoopbackNode':
        return self.start()

    def __exit__(self, *_exc) -> None:
        self.stop()
