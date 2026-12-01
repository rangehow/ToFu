"""tests/desktop/test_desktop_exec_streaming.py — server-side stream reassembly & process-worker contracts.

Node-side process supervision and delete-target containment live in Rust
(``packages/tofu-node/src/commands/exec.rs``, ``project.rs``, ``tests/exec.rs``).
This file pins the Python server bridge stream reassembly, poll route stream
ingestion, and ``lib.paper.builds.process_worker`` contracts.

Run:  pytest tests/desktop/test_desktop_exec_streaming.py -m unit -v
"""

from __future__ import annotations

import os
import sys
import threading
import time
from types import SimpleNamespace

import pytest

pytestmark = [pytest.mark.unit, pytest.mark.serial]

from lib.desktop import bridge as db


# ═══════════════════════════════════════════════════════════
#  服务器桥:resolve_streams 拼帧 / 去重 / TTL
# ═══════════════════════════════════════════════════════════

@pytest.fixture()
def clean_streams():
    with db.command_queue_lock:
        db._streams.clear()
        db.command_queue['c1'] = {
            'id': 'c1', 'type': 'project_run_command', 'params': {},
            'created_at': time.time(), 'event': threading.Event(),
            'result': None, 'error': None, 'user_id': 'owner',
            'target_agent_id': 'agent-A', 'claimed_agent_id': 'agent-A',
        }
    yield
    with db.command_queue_lock:
        db._streams.clear()
        db.command_queue.pop('c1', None)
        db.command_queue.pop('c9', None)


@pytest.mark.unit
class TestBridgeStreams:
    def _frames(self, cmd='c1'):
        return [
            {'cmd_id': cmd, 'seq': 2, 'stream': 'stdout', 'data': 'B', 'done': False},
            {'cmd_id': cmd, 'seq': 1, 'stream': 'stdout', 'data': 'A', 'done': False},
            {'cmd_id': cmd, 'seq': 3, 'stream': 'stderr', 'data': 'E', 'done': False},
            {'cmd_id': cmd, 'seq': 4, 'stream': 'meta', 'data': '', 'done': True},
        ]

    def test_reassembly_orders_by_seq(self, clean_streams):
        db.resolve_streams(
            self._frames(), agent_id='agent-A', user_id='owner')
        stream = db.get_command_stream('c1')
        assert stream['stdout'] == 'AB'
        assert stream['stderr'] == 'E'
        assert stream['done'] is True

    def test_resend_dedupes_by_seq(self, clean_streams):
        # 断线重发同一批帧(agent outbox 前缀重传)不许双计
        db.resolve_streams(
            self._frames(), agent_id='agent-A', user_id='owner')
        db.resolve_streams(
            self._frames(), agent_id='agent-A', user_id='owner')
        assert db.get_command_stream('c1')['stdout'] == 'AB'

    def test_done_persists_across_batches(self, clean_streams):
        db.resolve_streams(
            self._frames()[:2], agent_id='agent-A', user_id='owner')
        assert db.get_command_stream('c1')['done'] is False
        db.resolve_streams(
            self._frames()[2:], agent_id='agent-A', user_id='owner')
        assert db.get_command_stream('c1')['done'] is True

    def test_ttl_sweep_retains_unsettled_then_drops_completed(self, clean_streams, monkeypatch):
        db.resolve_streams(
            self._frames(), agent_id='agent-A', user_id='owner')
        with db.command_queue_lock:
            db._streams['c1']['updated_at'] = time.time() - 7200
        assert db.get_command_stream('c1') is not None
        with db.command_queue_lock:
            db.command_queue['c1']['event'].set()
        assert db.get_command_stream('c1') is None

    def test_unknown_command_stream_is_none(self, clean_streams):
        assert db.get_command_stream('nobody') is None


@pytest.mark.api
class TestPollRouteStreams:
    @pytest.fixture(autouse=True)
    def _fast_long_poll(self, monkeypatch):
        monkeypatch.setattr(db, 'POLL_WAIT_TIMEOUT', 0.2)

    @staticmethod
    def _auth():
        from lib.bridge_auth import process_agent_token
        return {'X-Bridge-Secret': process_agent_token()}

    def test_poll_body_streams_reach_bridge(self, flask_client, clean_streams):
        with db.command_queue_lock:
            db.command_queue['c9'] = {
                'id': 'c9', 'type': 'project_run_command', 'params': {},
                'created_at': time.time(), 'event': threading.Event(),
                'result': None, 'error': None, 'user_id': '1',
                'target_agent_id': 'stream-agent',
                'claimed_agent_id': 'stream-agent',
            }
        r = flask_client.post('/api/desktop/poll', json={
            'results': [],
            'agent': {'agent_id': 'stream-agent'},
            'streams': [{'cmd_id': 'c9', 'seq': 1, 'stream': 'stdout',
                         'data': 'hello', 'done': False}],
        }, headers=self._auth())
        assert r.status_code == 200
        assert db.get_command_stream('c9')['stdout'] == 'hello'

    def test_poll_without_streams_still_ok(self, flask_client, clean_streams):
        r = flask_client.post('/api/desktop/poll', json={
            'results': [], 'agent': {'agent_id': 'stream-agent'},
        }, headers=self._auth())
        assert r.status_code == 200


# ═══════════════════════════════════════════════════════════
#  lib.paper.builds.process_worker contracts
# ═══════════════════════════════════════════════════════════

def test_worker_refuses_retired_owner_before_command_side_effect(tmp_path):
    from lib.paper.builds.process_worker import main
    directory = tmp_path / 'tofu-desktop-command-owner-guard'
    directory.mkdir()
    ready = directory / 'ready'
    ready.write_bytes(b'1')
    output, errors, status = [directory / name for name in ('stdout', 'stderr', 'status.json')]
    output.touch()
    errors.touch()
    effect = tmp_path / 'must-not-exist'
    args = ['--desktop-streams', str(errors), str(status), '1', '0', '0', '0',
            str(os.getppid() + 1000000), str(ready), str(output), str(tmp_path), sys.executable,
            '-c', f'from pathlib import Path;Path({str(effect)!r}).touch()']
    assert main(args) == 125
    assert not effect.exists() and not directory.exists()


@pytest.mark.parametrize('command, expected', [
    (['cmd.exe', '/d', '/s', '/c', 'echo "a b" & x'], 'cmd.exe /d /s /c "echo "a b" & x"'),
    ([r'C:\Windows\System32\CMD.EXE', '/d', '/s', '/c', 'dir'],
     r'C:\Windows\System32\CMD.EXE /d /s /c "dir"'),
    (['git', 'commit', '-m', 'a "b"'], 'git commit -m "a \\"b\\""'),
    (['cmd.exe', '/c', 'echo "x"'], 'cmd.exe /c "echo \\"x\\""'),
])
def test_windows_supervisor_hands_cmd_its_tail_verbatim(command, expected):
    from lib.paper.builds.process_worker import windows_command_line
    assert windows_command_line(command) == expected


@pytest.mark.parametrize('birth,status,expected', [(1, 'running', True), (2, 'running', False), (1, 'zombie', False)])
def test_windows_pre_admission_owner_identity_checks_birth_and_liveness(monkeypatch, birth, status, expected):
    import psutil
    from lib.paper.builds import process_worker
    owner = SimpleNamespace(is_running=lambda: True, status=lambda: status, create_time=lambda: birth)
    monkeypatch.setattr(process_worker, 'os', SimpleNamespace(name='nt'))
    monkeypatch.setattr(psutil, 'Process', lambda pid: owner)
    assert process_worker._owner_alive(123, 1) is expected


@pytest.mark.parametrize('record', [
    '[]',
    '{"returncode":true,"error":null,"stopped":false}',
    '{"returncode":0,"error":[],"stopped":false}',
    '{"returncode":0,"stopped":false}',
])
def test_private_completion_record_refuses_malformed_status(tmp_path, record):
    from lib.paper.builds.process_worker import load_desktop_status
    status = tmp_path / 'status.json'
    status.write_text(record)
    with pytest.raises(ValueError):
        load_desktop_status(status)
