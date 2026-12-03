"""Real Rust ``tofu-node`` polling, owned resolution, TeX compilation and artifact transfer.

The HTTP seam is loopback against the in-process bridge; server cache and device
project are separate directories. The production Rust node polling loop, bridge,
compiler and scheduler run.
"""
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

import pytest

from lib.desktop import bridge
from lib.paper.builds import service
from lib.paper.builds.errors import BuildError
from tests.support import desktop_paper
from tests.support import paper_builds as fixtures

pytestmark = pytest.mark.unit
scheduler = fixtures.scheduler
device = desktop_paper.desktop_paper_device


def payload(**extra):
    return {'source': 'local', 'conv_id': 'owned-conversation', 'path': 'paper/main.tex',
            'request_id': 'edit-1', 'subscriber_id': 'reader', 'line': 3, **extra}


def wait_terminal(scheduler, task_id):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        task = scheduler.production.get(task_id)
        if task['status'] in ('done', 'error', 'aborted'):
            return task
        time.sleep(.05)
    raise AssertionError('Paper task did not settle')


def test_agent_build_crosses_the_real_poll_loop_and_preserves_immutable_location(device, scheduler, monkeypatch):
    if not shutil.which('latexmk') and not (Path(__file__).resolve().parents[2] / '.texlive/bin').is_dir():
        pytest.skip('TeX toolchain unavailable')
    monkeypatch.setattr(service, 'owned_settings', lambda *_: {'projectPath': 'remote:device:project'})

    def no_host(*args, **kwargs):
        raise AssertionError('Remote sources must not resolve on the server')

    monkeypatch.setattr(service, 'bind_host_document', no_host)
    accepted = service.start_preview(payload(), owner_user_id=7, scheduler=scheduler)
    task = wait_terminal(scheduler, accepted['task_id'])
    assert task['status'] == 'done', task.get('error')
    result = task['result']
    receipt = result['receipt']
    assert receipt['target'] == 'desktop' and receipt['version_verified']
    assert receipt['owner_user_id'] == 7 and receipt['document_id'] == accepted['document_id']
    assert result['location']['build_id'] == receipt['build_id'] and result['location']['page'] == 1
    unique = {command['id']: command['type'] for command in device.commands}
    assert list(unique.values()) == ['paper_resolve', 'paper_build']
    assert all(str(device.root) not in json.dumps(command) for command in device.commands)
    assert not any(bridge.stream_snapshot(command['id']) or
                   bridge.command_snapshot(command['id'])
                   for command in device.commands)
    with scheduler.cache.lease(7, receipt['document_id'], receipt['build_id']) as build:
        import fitz
        with fitz.open(build.directory / 'document.pdf') as pdf:
            assert 'A version from the desktop.' in pdf[0].get_text()
    (device.paper / 'main.tex').write_text('Later uncompiled source')
    assert service.locate_build(
        receipt['document_id'], receipt['build_id'],
        {'file': 'main.tex', 'line': 3}, owner_user_id=7, scheduler=scheduler) == result['location']
    assert all(len(frame['data'].encode()) <= 262144 for frame in device.frames)


def test_desktop_binding_rejects_foreign_owner_unowned_root_and_path_escape(device, scheduler, monkeypatch):
    monkeypatch.setattr(service, 'owned_settings', lambda *_: {'projectPath': 'remote:device:project'})
    with pytest.raises(BuildError, match='different bridge user'):
        service.start_preview(payload(), owner_user_id=8, scheduler=scheduler)
    with pytest.raises(BuildError, match='outside this conversation'):
        service.start_preview(payload(project_root='remote:device:unknown'), owner_user_id=7, scheduler=scheduler)
    with pytest.raises(BuildError, match='escapes share root'):
        service.start_preview(payload(path='../main.tex'), owner_user_id=7, scheduler=scheduler)
    assert not any(command['type'] == 'paper_build' for command in device.commands)


def test_desktop_build_requires_a_versioned_capability(device, scheduler, monkeypatch):
    from lib.paper.builds import desktop
    monkeypatch.setattr(service, 'owned_settings', lambda *_: {'projectPath': 'remote:device:project'})
    for capability in (None, True, 2):
        monkeypatch.setattr(desktop, 'online_agents', lambda: [
            {'agent_id': 'device', 'user_id': '7', 'capabilities': {'paper_build': capability}}])
        with pytest.raises(BuildError, match='Update the Desktop Agent'):
            service.start_preview(payload(), owner_user_id=7, scheduler=scheduler)
    assert not device.commands


def test_desktop_agent_shim_import_does_not_load_server_stack():
    script = '''import sys
import lib.desktop_agent
for name in ('quart', 'sqlite3', 'lib.storage', 'lib.production.runtime', 'lib.tasks_pkg', 'fitz', 'pymupdf'):
    assert name not in sys.modules, name
'''
    completed = subprocess.run([sys.executable, '-c', script], capture_output=True, text=True, timeout=15)
    assert completed.returncode == 0, completed.stderr


@pytest.mark.skipif(os.name != 'posix', reason='POSIX process cancellation fixture')
def test_detaching_the_last_viewer_cancels_device_process_and_releases_transport(
        scheduler, monkeypatch, tmp_path):
    """Detaching the last viewer sends paper_build_cancel to Rust tofu-node and retires its compiler."""
    import http.server
    import signal
    import threading
    from lib.desktop import device_policy
    from lib.desktop_wire import protocol_version
    from tests.channels.conftest import RecordClient
    from tests.support.tofu_node import node_command

    bridge.reset_state()
    device_policy.invalidate()
    monkeypatch.setattr(device_policy, '_default_client', RecordClient())
    device_policy.set_ceiling(7, 'device', {'exec': True}, expected_revision=0)
    root = tmp_path / 'device-project'
    paper = root / 'paper'
    paper.mkdir(parents=True)
    (paper / 'main.tex').write_text(
        '\\documentclass{article}\n\\begin{document}\nHOLD\n\\end{document}\n',
        encoding='utf-8',
    )
    pidfile = tmp_path / 'compiler.pid'
    fake_bin = tmp_path / 'fake-tex'
    fake_bin.mkdir()
    (fake_bin / 'latexmk').write_text(
        f'#!/bin/sh\necho $$ > {str(pidfile)!r}\nsleep 60\n', encoding='utf-8')
    (fake_bin / 'latexmk').chmod(0o755)
    (fake_bin / 'pdflatex').write_text("#!/bin/sh\necho 'pdfTeX 3.14 (fake)'\n", encoding='utf-8')
    (fake_bin / 'pdflatex').chmod(0o755)

    config = tmp_path / 'agent.json'
    config.write_text(json.dumps({
        'agent_id': 'device',
        'share_roots': [{'name': 'project', 'path': str(root)}],
    }), encoding='utf-8')
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(config))
    monkeypatch.setenv('TOFU_REMOTE_WORKTREE', '1')
    monkeypatch.setattr(service, 'owned_settings', lambda *_: {'projectPath': 'remote:device:project'})

    ready = threading.Event()
    commands: list[dict] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers.get('Content-Length') or 0)) or b'{}')
            agent_frame = body.get('agent') or {}
            real_id = str(agent_frame.get('agent_id') or 'device')
            bridge.register_agent('device', agent_frame, user_id='7')
            bridge.resolve_streams(body.get('streams') or [], agent_id='device', user_id='7')
            bridge.resolve_results(body.get('results') or [], agent_id='device', user_id='7')
            pending = bridge.take_pending_commands(agent_id='device', user_id='7')
            commands.extend(pending)
            ready.set()
            data = json.dumps({
                'commands': [dict(cmd, target_agent_id=real_id) for cmd in pending],
                'protocol_version': protocol_version(),
                'server_time': time.time(),
            }).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    srv_thread = threading.Thread(target=server.serve_forever, daemon=True)
    srv_thread.start()
    env = dict(
        os.environ,
        TOFU_DESKTOP_CONFIG=str(config),
        PATH=f'{fake_bin}{os.pathsep}' + os.environ.get('PATH', ''),
        NO_PROXY='*',
        no_proxy='*',
    )
    env.pop('TOFU_TEX_ROOT', None)
    log_path = tmp_path / 'cancel-node.log'
    with log_path.open('ab') as fh:
        proc = subprocess.Popen(
            node_command('--server', f'http://127.0.0.1:{server.server_address[1]}',
                         '--bridge-token', 'cancel-tok', '--poll-interval', '0.02', '--allow-exec'),
            env=env, stdin=subprocess.DEVNULL, stdout=fh, stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    try:
        assert ready.wait(15), log_path.read_text()[-2000:]
        accepted = service.start_preview(payload(), owner_user_id=7, scheduler=scheduler)
        deadline = time.monotonic() + 15
        while not pidfile.exists() and time.monotonic() < deadline:
            time.sleep(.02)
        assert pidfile.exists(), 'device compiler did not start:\n' + log_path.read_text()[-2000:]
        pid = int(pidfile.read_text().strip())
        assert scheduler.detach(accepted['task_id'], owner_user_id=7, subscriber_id='reader')
        assert wait_terminal(scheduler, accepted['task_id'])['status'] == 'aborted'
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                stat_text = Path(f'/proc/{pid}/stat').read_text()
                if ') Z ' in stat_text:
                    break
            except OSError:
                break
            time.sleep(.02)
        else:
            raise AssertionError(f'Device compiler {pid} survived preview cancellation')
        assert any(command['type'] == 'paper_build_cancel' for command in commands)
        assert not any(bridge.stream_snapshot(command['id']) for command in commands)
        assert not scheduler.cache.latest(7, accepted['document_id'])
    finally:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait(timeout=10)
        server.shutdown()
        server.server_close()
        srv_thread.join(timeout=5)
        device_policy.invalidate()
