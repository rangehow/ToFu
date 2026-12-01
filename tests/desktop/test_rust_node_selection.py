"""Phase 6 cutover tests: Rust ``tofu-node`` binary discovery, launch, and distribution.

Pins:
1. ``lib.desktop_wire.node_protocol.node_binary()`` resolution priority and
   fail-closed semantics on invalid explicit paths (with zero unregistered env knobs).
2. ``lib.desktop_agent.__main__.run_cli()`` exec'ing Rust ``tofu-node`` and
   failing closed with ``RustNodeBinaryError`` when no Rust binary exists.
3. ``desktop.launcher._node_links()`` selecting ``RustNodeLinks`` (and failing
   closed when no Rust binary exists), passing ``TOFU_DESKTOP_AGENT_TOKEN`` only
   to child env, parsing live link status lines, restarting on permission tier
   toggles, and stopping cleanly.
4. ``lib.desktop_dist`` staging/serving standalone ``kind='node'`` Rust binaries
   without shadowing ``kind='full'`` desktop installers, plus ``tofu.spec``
   bundling wiring.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import time

import pytest

pytestmark = pytest.mark.unit


def _make_executable(path: Path, body: str = '#!/bin/sh\nexit 0\n') -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding='utf-8')
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _wait_for(predicate, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.02)
    return False


# ── 1. node_binary() & node_command() discovery ────────────────────────


def test_node_binary_explicit_path_wins_and_fails_closed(tmp_path, monkeypatch):
    from lib.desktop_wire import node_protocol

    fallback = _make_executable(tmp_path / 'repo' / 'tofu-node')
    explicit = _make_executable(tmp_path / 'explicit' / 'tofu-node')
    monkeypatch.setattr(node_protocol, '_bundled_node_candidates', lambda: [])
    monkeypatch.setattr(node_protocol, '_repo_node_candidates', lambda: [fallback])
    monkeypatch.setattr(node_protocol.shutil, 'which', lambda _name: str(fallback))

    assert node_protocol.node_binary(explicit) == str(explicit)

    # Missing file fails closed — never falls back to PATH or repo release build.
    with pytest.raises(node_protocol.RustNodeBinaryError):
        node_protocol.node_binary(tmp_path / 'does-not-exist')

    # Directory fails closed.
    with pytest.raises(node_protocol.RustNodeBinaryError):
        node_protocol.node_binary(tmp_path)

    # Non-executable regular file fails closed.
    not_exec = tmp_path / 'not-exec'
    not_exec.write_text('#!/bin/sh\n', encoding='utf-8')
    not_exec.chmod(0o644)
    with pytest.raises(node_protocol.RustNodeBinaryError):
        node_protocol.node_binary(not_exec)


def test_node_binary_discovery_priority_order(tmp_path, monkeypatch):
    from lib.desktop_wire import node_protocol

    bundled = _make_executable(tmp_path / 'bundle' / 'tofu-node')
    on_path = _make_executable(tmp_path / 'path' / 'tofu-node')
    repo_node = _make_executable(tmp_path / 'release' / 'tofu-node')
    repo_tofu = _make_executable(tmp_path / 'release' / 'tofu')

    monkeypatch.setattr(node_protocol, '_bundled_node_candidates', lambda: [bundled])
    monkeypatch.setattr(node_protocol.shutil, 'which', lambda _name: str(on_path))
    monkeypatch.setattr(node_protocol, '_repo_node_candidates', lambda: [repo_node, repo_tofu])

    # 1. Bundled beats PATH and repo release.
    assert node_protocol.node_binary() == str(bundled)

    # 2. PATH beats repo release.
    monkeypatch.setattr(node_protocol, '_bundled_node_candidates', lambda: [])
    assert node_protocol.node_binary() == str(on_path)

    # 3. Repo release tofu-node beats repo release tofu.
    monkeypatch.setattr(node_protocol.shutil, 'which', lambda _name: None)
    assert node_protocol.node_binary() == str(repo_node)

    # 4. Repo release tofu is used when standalone tofu-node is absent.
    repo_node.unlink()
    assert node_protocol.node_binary() == str(repo_tofu)

    # 5. Returns None when nothing exists.
    repo_tofu.unlink()
    assert node_protocol.node_binary() is None


def test_bundled_candidates_never_probe_bare_tofu_name(tmp_path, monkeypatch):
    from lib.desktop_wire import node_protocol

    fake_exe = tmp_path / 'Tofu' / 'Tofu'
    fake_exe.parent.mkdir(parents=True)
    fake_exe.write_text('', encoding='utf-8')
    monkeypatch.setattr(sys, 'frozen', True, raising=False)
    monkeypatch.setattr(sys, '_MEIPASS', str(tmp_path / 'Tofu' / '_internal'), raising=False)
    monkeypatch.setattr(sys, 'executable', str(fake_exe))

    candidates = node_protocol._bundled_node_candidates()
    assert candidates
    assert all(p.stem.lower() == 'tofu-node' for p in candidates)


def test_node_command_handles_both_tofu_node_and_legacy_tofu_binary(tmp_path, monkeypatch):
    from lib.desktop_wire import node_protocol

    standalone = _make_executable(tmp_path / 'tofu-node')
    umbrella = _make_executable(tmp_path / 'tofu')

    assert node_protocol.node_command('--allow-write', binary=standalone) == [
        str(standalone), '--allow-write',
    ]
    assert node_protocol.node_command('--allow-write', binary=umbrella) == [
        str(umbrella), 'node', '--allow-write',
    ]

    monkeypatch.setattr(node_protocol, 'node_binary', lambda _explicit=None: None)
    assert node_protocol.node_command('--allow-write') is None


def test_permission_flags_follow_contract():
    from lib.desktop_wire.node_protocol import permission_flags

    assert permission_flags(None) == []
    assert permission_flags({}) == []
    assert permission_flags({
        'allow_write': True,
        'allow_exec': False,
        'allow_gui': True,
        'allow_codex_login': True,
        'allow_unknown_tier': True,
    }) == ['--allow-write', '--allow-gui', '--allow-codex-login']


# ── 2. lib/desktop_agent/__main__.py default CLI cutover ───────────────


def test_cli_entry_delegates_to_rust_node_and_fails_closed_when_absent(monkeypatch):
    import lib.desktop_agent.__main__ as entry
    from lib.desktop_wire.node_protocol import RustNodeBinaryError

    exec_calls: list[tuple[str, list[str]]] = []

    monkeypatch.setattr(entry, 'node_command', lambda *args: ['/opt/bin/tofu-node', *args])
    monkeypatch.setattr(entry.os, 'execv', lambda path, argv: exec_calls.append((path, list(argv))))
    monkeypatch.setattr(entry.os, 'name', 'posix')

    entry.run_cli(['--allow-write', '--poll-interval', '0.5'])
    assert exec_calls == [('/opt/bin/tofu-node', ['/opt/bin/tofu-node', '--allow-write', '--poll-interval', '0.5'])]

    exec_calls.clear()
    monkeypatch.setattr(entry, 'node_command', lambda *args: None)
    with pytest.raises(RustNodeBinaryError, match='packages/tofu-node'):
        entry.run_cli(['--allow-exec'])
    assert exec_calls == []


def test_python_m_lib_desktop_agent_execs_tofu_node_on_path(tmp_path):
    """Black-box subprocess proof: ``python -m lib.desktop_agent`` execs ``tofu-node``."""
    bindir = tmp_path / 'bin'
    stub = _make_executable(
        bindir / 'tofu-node',
        '#!/bin/sh\nprintf "RUST_NODE_OK:%s\\n" "$*"\n',
    )
    env = dict(os.environ)
    env['PATH'] = f'{bindir}{os.pathsep}' + env.get('PATH', '')
    repo_root = str(Path(__file__).resolve().parents[2])
    env['PYTHONPATH'] = repo_root

    proc = subprocess.run(
        [sys.executable, '-m', 'lib.desktop_agent', '--allow-write', '--poll-interval', '0.25'],
        cwd=repo_root,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stderr
    assert 'RUST_NODE_OK:--allow-write --poll-interval 0.25' in proc.stdout
    assert stub.is_file()


# ── 3. desktop/launcher.py + RustNodeLinks cutover ─────────────────────


@pytest.mark.parametrize('line,expected', [
    ('123.0 INFO [tofu-node] Link status (http://127.0.0.1:15000): Ok { via_browser: false }',
     ('http://127.0.0.1:15000', {'state': 'ok', 'transport': 'direct'})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Ok { via_browser: true }',
     ('https://home.test', {'state': 'ok', 'transport': 'browser'})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Pending("ABCD-1234")',
     ('https://home.test', {'state': 'pending', 'fingerprint': 'ABCD-1234'})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Auth',
     ('https://home.test', {'state': 'auth'})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Proxy',
     ('https://home.test', {'state': 'proxy'})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Conflict { reason: "duplicate_boot" }',
     ('https://home.test', {'state': 'conflict', 'reason': 'duplicate_boot'})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Http(503)',
     ('https://home.test', {'state': 'http', 'code': 503})),
    ('123.0 INFO [tofu-node] Link status (https://home.test): Unreachable',
     ('https://home.test', {'state': 'unreachable'})),
])
def test_parse_rust_status_line_covers_all_variants(line, expected):
    from lib.desktop_agent.links import _parse_rust_status_line

    assert _parse_rust_status_line(line) == expected


def test_launcher_prefers_rust_node_links_and_restarts_on_permission_sync(tmp_path, monkeypatch):
    from desktop import launcher
    from lib.desktop_agent.links import RustNodeLinks
    from lib.desktop_wire import node_protocol

    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'desktop_agent.json'))
    monkeypatch.setattr(launcher, '_log', lambda _msg: None)

    record_file = tmp_path / 'invocations.jsonl'
    stub = _make_executable(
        tmp_path / 'tofu-node',
        f"""#!{sys.executable}
import json, os, signal, sys, time

if len(sys.argv) > 1 and sys.argv[1] == "host-identity":
    key = "b" * 32
    print(json.dumps({{
        "host_key": key,
        "phase0_host_key": key,
        "host_facts": {{"machine": "m" * 32, "hostname": "h" * 32, "container": ""}},
        "fingerprint": "BBBB-BBBB",
        "hostname": "stub-host",
        "platform": "linux",
    }}))
    sys.exit(0)

record = {{
    "argv": sys.argv[1:],
    "token": os.environ.get("TOFU_DESKTOP_AGENT_TOKEN", ""),
}}
with open({str(record_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps(record) + "\\n")

local_url = ""
if "--local-server" in sys.argv:
    local_url = sys.argv[sys.argv.index("--local-server") + 1]
print(f"1.000 INFO [tofu-node] Link status ({{local_url}}): Ok {{{{ via_browser: false }}}}", flush=True)

stop = False
def _stop(_signum, _frame):
    global stop
    stop = True
signal.signal(signal.SIGTERM, _stop)
while not stop:
    time.sleep(0.05)
""",
    )

    monkeypatch.setattr(node_protocol, 'node_binary', lambda explicit=None: str(stub) if explicit is None else str(explicit))

    state: dict = {}
    links = launcher._node_links(state)
    assert isinstance(links, RustNodeLinks)
    try:
        launcher._start_computer_control(15432, state)
        assert state['enabled'] is True
        assert 'TOFU_DESKTOP_AGENT_TOKEN' not in os.environ
        assert _wait_for(lambda: any(
            row['id'] == 'local' and row['last_status'].get('state') == 'ok'
            for row in links.statuses()
        ))

        state['perms']['allow_write'] = True
        assert links.sync_permissions() is True
        assert _wait_for(lambda: record_file.exists() and len(record_file.read_text().splitlines()) >= 2)
    finally:
        launcher._stop_computer_control(state)

    assert state['enabled'] is False
    invocations = [json.loads(line) for line in record_file.read_text().splitlines()]
    assert len(invocations) == 2
    assert invocations[0]['argv'] == ['--local-server', 'http://127.0.0.1:15432']
    assert invocations[0]['token']
    assert invocations[1]['argv'] == ['--allow-write', '--local-server', 'http://127.0.0.1:15432']
    assert invocations[1]['token'] == invocations[0]['token']

    # Fail closed when no Rust binary is available (Python NodeLinks is retired).
    monkeypatch.setattr(node_protocol, 'node_binary', lambda _explicit=None: None)
    with pytest.raises(node_protocol.RustNodeBinaryError, match='packages/tofu-node'):
        launcher._node_links({})


# ── 4. lib/desktop_dist + tofu.spec Rust node staging ──────────────────


def test_desktop_dist_stages_rust_node_without_shadowing_full_installer(tmp_path, monkeypatch):
    from lib.desktop_dist import builder, store
    from lib.desktop_wire.node_protocol import RustNodeBinaryError

    dist_store = tmp_path / 'store'
    monkeypatch.setenv('TOFU_DESKTOP_DIST_DIR', str(dist_store))

    binary = _make_executable(tmp_path / 'bin' / 'tofu-node', '#!/bin/sh\necho tofu-node\n')
    expected_sha = hashlib.sha256(binary.read_bytes()).hexdigest()

    entry = store.stage_node_binary(
        binary,
        version='0.20.0',
        os_key='linux',
        arch='x86_64',
        source='built',
    )
    assert entry['kind'] == 'node'
    assert entry['filename'] == builder.node_artifact_name('0.20.0', 'x86_64')
    assert entry['sha256'] == expected_sha
    assert store.resolve_file(entry['filename']) == str(dist_store / entry['filename'])
    assert store.find_node_binary('linux', 'x86_64')['filename'] == entry['filename']
    assert store.find_node_binary('linux', 'arm64') is None

    # Full installer lookup stays completely isolated from kind='node'.
    assert store.find_for_platform('linux', 'x86_64') == []

    # Invalid explicit source fails closed.
    with pytest.raises(RustNodeBinaryError):
        store.stage_node_binary(tmp_path / 'missing-tofu-node', version='0.20.0')


def test_builder_records_bundled_rust_node_alongside_linux_archive(tmp_path, monkeypatch):
    from lib.desktop_dist import builder, store

    dist_store = tmp_path / 'store'
    monkeypatch.setenv('TOFU_DESKTOP_DIST_DIR', str(dist_store))

    def _fake_pipeline(workdir, _version, _sha, _log_fh):
        dist = Path(workdir) / 'dist'
        internal = dist / 'Tofu' / '_internal'
        internal.mkdir(parents=True)
        (dist / 'Tofu' / 'Tofu').write_text('fake-launcher', encoding='utf-8')
        _make_executable(internal / 'tofu-node', '#!/bin/sh\necho rust-node\n')
        return str(dist)

    monkeypatch.setattr(builder, '_pipeline', _fake_pipeline)
    builder._run('test')

    st = builder.state()
    assert st['state'] == 'ok', st
    full_name = builder.artifact_name(st['version'])
    node_name = builder.node_artifact_name(st['version'], 'x86_64')
    assert store.resolve_file(full_name) is not None
    assert store.resolve_file(node_name) is not None
    full_rows = store.find_for_platform('linux', 'x86_64')
    assert full_rows and all(r['filename'] == full_name for r in full_rows)
    assert node_name not in {r['filename'] for r in full_rows}
    assert store.find_node_binary('linux', 'x86_64')['filename'] == node_name


def test_tofu_spec_bundles_rust_tofu_node_when_present():
    spec_text = (Path(__file__).resolve().parents[2] / 'tofu.spec').read_text(encoding='utf-8')
    assert "'packages', 'tofu-node', 'target', 'release', _tofunode_name" in spec_text
    assert '_bundled_binaries.append((_tofunode_binary, \'.\'))' in spec_text


# ── 5. Native Rust tofu-node CLI subcommands (config / attach / host-identity) ──


def test_rust_node_config_and_attach_subcommands_round_trip(tmp_path):
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import threading
    from tests.support.tofu_node import node_command as built_node_command

    cfg_path = tmp_path / 'desktop_agent.json'
    env = dict(os.environ, TOFU_DESKTOP_CONFIG=str(cfg_path), NO_PROXY='*', no_proxy='*')

    # 1. config show on empty config
    show0 = subprocess.run(
        built_node_command('config', 'show', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    data0 = json.loads(show0.stdout)
    assert data0['path'] == str(cfg_path)
    assert data0['computer_control']['enabled'] is False

    # 2. config set-permissions persists computer_control toggles
    set_p = subprocess.run(
        built_node_command(
            'config', 'set-permissions', '--enable', '--allow-write', '--allow-exec', '--json',
        ),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    pdata = json.loads(set_p.stdout)
    assert pdata['enabled'] is True
    assert pdata['perms']['allow_write'] is True
    assert pdata['perms']['allow_exec'] is True
    assert pdata['perms']['allow_gui'] is False

    deny_p = subprocess.run(
        built_node_command('config', 'set-permissions', '--deny-exec', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    ddata = json.loads(deny_p.stdout)
    assert ddata['enabled'] is True
    assert ddata['perms']['allow_write'] is True
    assert ddata['perms']['allow_exec'] is False

    # 3. attach <pair_code> --server URL --json redeems and persists
    class _PairHandler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers.get('Content-Length') or 0)) or b'{}')
            assert self.path == '/api/desktop/pair'
            assert body['code'] == '123456'
            payload = json.dumps({'id': 'cred-9', 'token': 'secret-bridge-token'}).encode()
            self.send_response(201)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    srv = ThreadingHTTPServer(('127.0.0.1', 0), _PairHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    server_url = f'http://127.0.0.1:{srv.server_port}'
    try:
        attached = subprocess.run(
            built_node_command('attach', '123456', '--server', server_url, '--no-browser', '--json'),
            env=env, capture_output=True, text=True, check=True, timeout=15,
        )
    finally:
        srv.shutdown()
        srv.server_close()
    record = json.loads(attached.stdout)
    assert record['url'] == server_url
    assert record['secret'] == 'secret-bridge-token'
    assert record['fingerprint']

    # 4. config list-services omits raw secret and lists the attached service
    listed = subprocess.run(
        built_node_command('config', 'list-services', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    assert 'secret-bridge-token' not in listed.stdout
    services = json.loads(listed.stdout)['services']
    assert len(services) == 1
    assert services[0]['id'] == record['id']
    assert services[0]['has_secret'] is True

    # 5. config remove-service drops it cleanly
    removed = subprocess.run(
        built_node_command('config', 'remove-service', record['id'], '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    assert json.loads(removed.stdout) == {'id': record['id'], 'removed': True}
    listed2 = subprocess.run(
        built_node_command('config', 'list-services', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    assert json.loads(listed2.stdout)['services'] == []
