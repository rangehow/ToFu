"""Owned Rust ``tofu-node`` fixture wired to the in-process bridge for paper builds."""
from __future__ import annotations

import http.server
import json
import os
import signal
import subprocess
import threading
import time
from types import SimpleNamespace

import pytest

from lib.desktop import bridge, device_policy
from lib.desktop_wire import protocol_version
from tests.channels.conftest import RecordClient
from tests.support.tofu_node import node_command


@pytest.fixture
def desktop_paper_device(tmp_path, monkeypatch, request):
    options = getattr(request, 'param', {})
    owner = str(options.get('owner_user_id', 7))
    for name in ('command_queue', '_streams', '_agents'):
        monkeypatch.setattr(bridge, name, {})
    device_policy.invalidate()
    monkeypatch.setattr(device_policy, '_default_client', RecordClient())
    device_policy.set_ceiling(
        int(owner), 'device',
        {'exec': True, 'write': bool(options.get('allow_write'))},
        expected_revision=0,
    )
    root = tmp_path / 'device-project'
    paper = root / 'paper'
    paper.mkdir(parents=True)
    (paper / 'main.tex').write_text(
        '\\documentclass{article}\n\\begin{document}\n'
        'A version from the desktop.\n\\end{document}\n',
        encoding='utf-8',
    )
    config = tmp_path / 'agent.json'
    config.write_text(json.dumps({
        'agent_id': 'device',
        'share_roots': [{'name': 'project', 'path': str(root)}],
    }), encoding='utf-8')
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(config))
    monkeypatch.setenv('TOFU_REMOTE_WORKTREE', '1')

    temporary = tmp_path / 'device-temporary'
    temporary.mkdir()
    ready = threading.Event()
    commands: list[dict] = []
    sent_frames: list[dict] = []
    lock = threading.Lock()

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
            agent_frame = body.get('agent') or {}
            assert agent_frame.get('capabilities', {}).get('paper_build') == 1, agent_frame
            real_id = str(agent_frame.get('agent_id') or 'device')
            # Mirror the node under the canonical fixture ID 'device' while stamping
            # outgoing commands with the node's own agent_id so bridge v3 target check passes.
            bridge.register_agent('device', agent_frame, user_id=owner)
            bridge.resolve_streams(body.get('streams') or [], agent_id='device', user_id=owner)
            bridge.resolve_results(body.get('results') or [], agent_id='device', user_id=owner)
            pending = bridge.take_pending_commands(agent_id='device', user_id=owner)
            rewritten = [dict(cmd, target_agent_id=real_id) for cmd in pending]
            with lock:
                sent_frames.extend(body.get('streams') or [])
                commands.extend(pending)
            ready.set()
            payload = json.dumps({
                'commands': rewritten,
                'protocol_version': protocol_version(),
                'server_time': time.time(),
            }).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    url = f'http://127.0.0.1:{server.server_address[1]}'

    env = dict(
        os.environ,
        TOFU_DESKTOP_CONFIG=str(config),
        TMPDIR=str(temporary),
        NO_PROXY='*',
        no_proxy='*',
        **(options.get('env') or {}),
    )
    flags = ['--allow-exec']
    if options.get('allow_write'):
        flags.append('--allow-write')
    log_path = tmp_path / 'paper-node.log'
    with log_path.open('ab') as log_fh:
        proc = subprocess.Popen(
            node_command('--server', url, '--bridge-token', 'paper-fixture-token',
                         '--poll-interval', '0.02', *flags),
            env=env, stdin=subprocess.DEVNULL, stdout=log_fh, stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    try:
        assert ready.wait(15), 'Rust tofu-node never polled:\n' + log_path.read_text()[-2000:]
        yield SimpleNamespace(
            root=root, paper=paper, proc=proc, commands=commands,
            frames=sent_frames, temporary=temporary, log_path=log_path,
        )
    finally:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait(timeout=10)
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
        device_policy.invalidate()
