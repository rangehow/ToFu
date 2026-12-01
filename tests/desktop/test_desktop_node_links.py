"""Node links: Rust ``tofu-node`` child supervision and attachment config rules.

Contract: docs/modules/remote_execution.md ("Nodes and pairing",
"Client execution and connection lifecycle"); owner lib/desktop_agent/links.py.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import time

import pytest

pytestmark = pytest.mark.unit


def _make_stub_node(tmp_path: Path, record_file: Path) -> Path:
    """An executable ``tofu-node`` test double delegating config/links/host-identity to Rust."""
    from tests.support.tofu_node import node_binary as built_node_binary

    real_node = str(built_node_binary())
    stub = tmp_path / 'tofu-node'
    stub.write_text(
        f"""#!{sys.executable}
import hashlib, json, os, signal, sys, time

if len(sys.argv) > 1 and sys.argv[1] in ("host-identity", "config", "links", "post-install"):
    os.execv({real_node!r}, [{real_node!r}, *sys.argv[1:]])

if len(sys.argv) > 1 and sys.argv[1] == "attach":
    spec = json.loads(sys.stdin.read() or "{{}}")
    raw = str(spec.get("input") or "")
    base = raw.split("#", 1)[0].rstrip("/")
    tok = os.environ.get("STUB_ATTACH_TOKEN", "tok-new")
    att_id = hashlib.sha256(base.encode()).hexdigest()[:12]
    print(json.dumps({{
        "id": att_id,
        "url": base,
        "secret": tok,
        "candidates": [],
        "label": base,
        "paired_at": time.time(),
        "state": "active",
        "fingerprint": "ABCD-1234",
    }}))
    sys.exit(0)

cfg_path = os.environ.get("TOFU_DESKTOP_CONFIG", "")
attachments = []
if cfg_path and os.path.isfile(cfg_path):
    data = json.loads(open(cfg_path, encoding="utf-8").read() or "{{}}")
    attachments = list(data.get("attachments") or [])
    for rows in (data.get("host_attachments") or {{}}).values():
        attachments.extend(rows)

record = {{
    "argv": sys.argv[1:],
    "token": os.environ.get("TOFU_DESKTOP_AGENT_TOKEN", ""),
    "urls": [r.get("url") for r in attachments if r.get("state", "active") == "active"],
    "secrets": {{r.get("url"): r.get("secret") for r in attachments if r.get("state", "active") == "active"}},
}}
with open({str(record_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps(record) + "\\n")

if "--local-server" in sys.argv:
    local_url = sys.argv[sys.argv.index("--local-server") + 1]
    print(f"1.0 INFO [tofu-node] Link status ({{local_url}}): Ok {{{{ via_browser: false }}}}", flush=True)
for row in attachments:
    if row.get("state", "active") != "active":
        continue
    label = row.get("label") or row.get("url") or ""
    if row.get("secret") == "tok-revoked":
        print(f"1.0 INFO [tofu-node] Link status ({{label}}): Auth", flush=True)
    else:
        print(f"1.0 INFO [tofu-node] Link status ({{label}}): Ok {{{{ via_browser: false }}}}", flush=True)

stop = False
def _stop(_signum, _frame):
    global stop
    stop = True
signal.signal(signal.SIGTERM, _stop)
while not stop:
    time.sleep(0.02)
""",
        encoding='utf-8',
    )
    stub.chmod(stub.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return stub


@pytest.fixture
def node(tmp_path, monkeypatch):
    """A ``RustNodeLinks`` over an isolated config and stub ``tofu-node`` binary."""
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'agent.json'))
    from lib.desktop_agent import links
    from lib.desktop_wire import node_protocol

    record_file = tmp_path / 'invocations.jsonl'
    stub = _make_stub_node(tmp_path, record_file)
    monkeypatch.setattr(
        node_protocol,
        'node_binary',
        lambda explicit=None: str(stub) if explicit is None else str(explicit),
    )

    def invocations() -> list[dict]:
        if not record_file.exists():
            return []
        return [json.loads(line) for line in record_file.read_text(encoding='utf-8').splitlines() if line]

    return links, stub, invocations


def _wait_for(predicate, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.02)
    return False


def _attach(url: str, secret: str) -> dict:
    from lib.desktop_agent.config import save_attachment
    from lib.desktop_wire.node_protocol import attachment_id
    return save_attachment({
        'id': attachment_id(url),
        'url': url,
        'secret': secret,
        'candidates': [url + '/alt'],
        'label': url,
        'state': 'active',
    })


def test_rust_node_links_supervises_local_and_remote_attachments(node):
    links, stub, invocations = node
    _attach('https://a.example', 'tok-a')
    _attach('https://b.example', 'tok-b')
    perms = {'allow_exec': False}
    runtime = links.RustNodeLinks(stub, perms, lambda _msg: None)
    try:
        assert runtime.start(local=('http://127.0.0.1:15432', 'process-cap')) is True
        assert _wait_for(lambda: len(invocations()) == 1)
        assert _wait_for(lambda: all(
            row['last_status'].get('state') == 'ok' for row in runtime.statuses()
        ))
        first = invocations()[0]
        assert first['argv'] == ['--local-server', 'http://127.0.0.1:15432']
        assert first['token'] == 'process-cap'
        assert 'TOFU_DESKTOP_AGENT_TOKEN' not in os.environ
        assert set(first['urls']) == {'https://a.example', 'https://b.example'}
        rows = {row['id']: row for row in runtime.statuses()}
        assert rows[links.LOCAL_LINK]['local'] is True
        assert sum(1 for row in rows.values() if not row['local']) == 2
    finally:
        assert runtime.stop() is True
    assert all(not row['enabled'] for row in runtime.statuses())


def test_revoked_status_line_marks_attachment_revoked(node):
    links, stub, _invocations = node
    record = _attach('https://a.example', 'tok-revoked')
    runtime = links.RustNodeLinks(stub, {}, lambda _msg: None)
    try:
        runtime.start()
        assert _wait_for(lambda: any(
            row['id'] == record['id'] and row['state'] == 'revoked'
            for row in runtime.statuses()
        ))
        row = next(r for r in runtime.statuses() if r['id'] == record['id'])
        assert row['last_status'] == {'state': 'auth'}
        assert row['enabled'] is False
    finally:
        runtime.stop()


def test_join_reloads_rust_node_and_leave_stops_it(node, monkeypatch):
    links, stub, invocations = node
    from lib.desktop_agent.config import attachments

    monkeypatch.setenv('STUB_ATTACH_TOKEN', 'tok-new')
    runtime = links.RustNodeLinks(stub, {}, lambda _msg: None)
    try:
        # No attachments and no local server yet → running flag set, nothing spawned.
        assert runtime.start() is False
        assert invocations() == []
        record = runtime.join(
            'https://c.example/proxy/15000/#tofu-pair=abcdefgh',
            node_id='node-1',
            name='laptop',
        )
        assert _wait_for(lambda: len(invocations()) == 1)
        assert invocations()[-1]['urls'] == ['https://c.example/proxy/15000']
        assert runtime.leave(record['id']) is True
        assert attachments() == []
        assert runtime.statuses() == []
    finally:
        runtime.stop()


def test_rejoining_one_attachment_renews_only_that_attachment(node, monkeypatch):
    links, stub, invocations = node
    from lib.desktop_agent.config import attachments

    a = _attach('https://a.example', 'tok-a')
    b = _attach('https://b.example', 'tok-b')
    monkeypatch.setenv('STUB_ATTACH_TOKEN', 'tok-renewed')
    runtime = links.RustNodeLinks(stub, {'allow_exec': False}, lambda _msg: None)
    try:
        runtime.start()
        assert _wait_for(lambda: len(invocations()) == 1)
        renewed = runtime.join(a['url'] + '/#tofu-pair=abcdefgh', node_id='node-1')
        assert renewed['id'] == a['id']
        assert _wait_for(lambda: len(invocations()) == 2)
        assert invocations()[-1]['secrets'] == {
            'https://a.example': 'tok-renewed',
            'https://b.example': 'tok-b',
        }
        assert next(row for row in attachments() if row['id'] == b['id']) == b
        assert len(attachments()) == 2
    finally:
        runtime.stop()


def test_links_module_import_is_headless():
    code = '''import sys
import lib.desktop_agent.links
assert not any(name in sys.modules for name in
               ('server', 'quart', 'tkinter', 'pystray', 'PIL', 'desktop.launcher'))
'''
    result = subprocess.run([sys.executable, '-c', code], capture_output=True, text=True)
    assert result.returncode == 0, result.stderr


def test_launcher_runs_the_local_link_read_only_by_default(node, monkeypatch):
    _links, _stub, invocations = node
    from desktop import launcher
    from lib.desktop_agent._permissions import safe_default

    monkeypatch.setattr(launcher, '_log', lambda _msg: None)
    state: dict = {}
    try:
        launcher._start_computer_control(15432, state)
        launcher._start_computer_control(15432, state)
        assert _wait_for(lambda: len(invocations()) == 1)
        assert invocations()[0]['argv'] == ['--local-server', 'http://127.0.0.1:15432']
        assert state['perms'] == safe_default()
        assert state['enabled'] is True
    finally:
        launcher._stop_computer_control(state)
    assert not state['enabled']


def test_route_association_uses_only_saved_routes_and_refuses_ambiguous_renewal(node):
    from lib.desktop_agent import config
    a = _attach('http://127.0.0.1:19301', 'a')
    b = _attach('http://127.0.0.1:19302', 'b')
    incoming = dict(b, id='new-id', url='http://127.0.0.1:19303',
                    candidates=[a['url']])
    assert config.save_attachment(incoming, renew_route=True)['id'] == 'new-id'
    config.update_attachment(a['id'], candidates=[incoming['url']])
    before = config.attachments()
    with pytest.raises(ValueError, match='multiple saved attachments'):
        config.save_attachment(dict(incoming, secret='renewed'), renew_route=True)
    assert config.attachments() == before


def test_rust_node_links_and_post_install_cli_subcommands(tmp_path, monkeypatch):
    from tests.support.tofu_node import node_command

    # 1. links parse handles pairing link, 6-digit code, legacy token, and invalid input.
    parsed = json.loads(subprocess.run(
        node_command('links', 'parse', 'https://home.example/#tofu-pair=secret123', '--json'),
        capture_output=True, text=True, check=True, timeout=15,
    ).stdout)
    assert parsed['kind'] == 'pairing'
    assert parsed['server_url'] == 'https://home.example'
    assert parsed['secret'] == 'secret123'

    # 2. links parse-status parses Rust status log lines cleanly.
    status_proc = subprocess.run(
        node_command('links', 'parse-status', '--stdin', '--json'),
        input='1.0 INFO [tofu-node] Link status (Home): Ok { via_browser: true }\n',
        capture_output=True, text=True, check=True, timeout=15,
    )
    assert json.loads(status_proc.stdout)['statuses']['Home'] == {
        'state': 'ok', 'transport': 'browser',
    }

    # 3. post-install status, mark-prompted, and check-chromium (shell-only cache).
    data_dir = tmp_path / 'data'
    cache_dir = tmp_path / 'ms-playwright'
    shell_bin = (
        cache_dir / 'chromium_headless_shell-1223'
        / 'chrome-headless-shell-linux64' / 'chrome-headless-shell'
    )
    shell_bin.parent.mkdir(parents=True)
    shell_bin.write_text('bin', encoding='utf-8')
    env = dict(os.environ, PLAYWRIGHT_BROWSERS_PATH=str(cache_dir))
    env.pop('HYPERFRAMES_BROWSER_PATH', None)

    st1 = json.loads(subprocess.run(
        node_command('post-install', 'status', '--data-dir', str(data_dir), '--no-system', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    ).stdout)
    assert st1['first_launch'] is True
    assert st1['components'][0]['installed'] is True
    assert st1['components'][0]['executable'] == str(shell_bin)

    subprocess.run(
        node_command('post-install', 'mark-prompted', '--data-dir', str(data_dir), '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    st2 = json.loads(subprocess.run(
        node_command('post-install', 'status', '--data-dir', str(data_dir), '--no-system', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    ).stdout)
    assert st2['first_launch'] is False
