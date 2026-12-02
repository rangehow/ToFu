"""Vertical cutover tests for the standalone pure-Rust `tofu-channels-router` engine.

Proves single-path Rust execution across BOTH `lib/channels/` and `lib/router/`,
persistent JSON-lines daemon reuse/respawn, GC finalization & lock-discipline
safety, stdlib JSON monkeypatch immunity, CLI subcommands, fail-closed missing-
binary behavior (zero Python fallback), zero new env knobs, `#![forbid(unsafe_code)]`,
standalone workspace isolation, and zero `libpython` dynamic linkage.
"""
from __future__ import annotations

import ast
import gc
import json
from pathlib import Path
import shutil
import subprocess
import sys
from datetime import datetime

import pytest

from lib.channels import _rust_bridge as bridge

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]
CRATE_DIR = REPO_ROOT / 'packages' / 'tofu-channels-router'


def test_single_path_rust_execution_channels_and_router(monkeypatch):
    """Representative pure-domain entry points in BOTH `lib/channels/` and `lib/router/`
    route exclusively through `lib.channels._rust_bridge.call`."""
    seen_ops: list[str] = []
    real_call = bridge.call

    def spy(op: str, payload=None, *, strict_json: bool = False):
        seen_ops.append(op)
        return real_call(op, payload, strict_json=strict_json)

    monkeypatch.setattr(bridge, 'call', spy)

    # Patch module-level imported `_rust` aliases only via reloading? No — spy on
    # `_exchange_pipe` so every already-imported `from lib.channels._rust_bridge import call as _rust`
    # call is observed at the wire boundary too!
    wire_ops: list[str] = []
    real_exchange = bridge._exchange_pipe

    def spy_exchange(binary: str, wire_line: str, op: str) -> str:
        wire_ops.append(op)
        return real_exchange(binary, wire_line, op)

    monkeypatch.setattr(bridge, '_exchange_pipe', spy_exchange)

    # ── lib/channels/ domain calls ──
    from lib.channels.bots import ids as bot_ids, session as bot_session
    from lib.channels.github import adapter as gh_adapter, normalize as gh_norm
    from lib.channels.model import ThreadKey, approval_code
    from lib.channels.outbox import part_marker, split_marker
    from lib.channels.policy import effective_mode

    tk = ThreadKey.parse('dx:uid:12345')
    assert (tk.channel, tk.kind, tk.external_id) == ('dx', 'uid', '12345')
    assert len(approval_code('item-abc')) >= 4
    assert effective_mode(tk, {}, {}) in ('ignore', 'mentions', 'watch', 'command', 'context')
    marker = part_marker('item-1', 3)
    assert split_marker(marker) == ('item-1', 3)
    assert gh_norm.mentions('hello @octocat', 'octocat') is True
    assert gh_adapter.due_work(1000, next_poll_at=5000, poll_requested=False,
                               outbox_pending=False, blocked_until=0) == (False, False, 4.0)
    enc = bot_ids.encode('peer@wechat')
    assert bot_ids.decode(enc) == 'peer@wechat'
    assert bot_session.account_binding({'appId': 'a1'}) == ('a1', None, None, None)

    # ── lib/router/ domain calls ──
    from lib.router import home as router_home
    from lib.router.office_facts import _board_fact
    from lib.router.portfolio import ranking as portfolio_ranking
    from lib.router.proactive import digest_messages, held as proactive_held
    from lib.router.project_execution_health import execution_health_wire
    from lib.router.watchdog.signals import FaultSignals

    msgs = digest_messages.messages('en')
    assert 'title' in msgs and msgs['title']
    ranked = portfolio_ranking.rank([
        {'opportunityId': 'o1', 'state': 'proposed',
         'value': {'amount': 10, 'probability': 0.5, 'unit': 'cny_per_day'},
         'validation': {'cost': {'gpuHours': 10}}, 'createdAt': 1},
        {'opportunityId': 'o2', 'state': 'proposed',
         'value': {'amount': 500, 'probability': 0.9, 'unit': 'cny_per_day'},
         'validation': {'cost': {'gpuHours': 5}}, 'createdAt': 2},
    ])
    assert ranked[0]['opportunity']['opportunityId'] == 'o2'
    assert proactive_held.quiet_hours_active(datetime(2026, 1, 1, 2, 30)) is True
    sid = FaultSignals(7).signal_id('storage', ['fence', 1000])
    assert len(sid) == 32 and all(ch in '0123456789abcdef' for ch in sid)
    assert execution_health_wire({'state': 'observed', 'turn_id': 't1', 'status': 'completed',
                                  'authority_withdrawn': False})['turnId'] == 't1'
    assert 'Global Router home' in router_home._seeds()['readme']
    bf = _board_fact({'conversationId': 'c1', 'projectPath': '/p'}, 4)
    assert bf['revision'] == 4

    channels_ops = [op for op in wire_ops if op.startswith('channels.')]
    router_ops = [op for op in wire_ops if op.startswith('router.')]
    assert len(channels_ops) >= 8, f'expected channels.* Rust ops, got {wire_ops}'
    assert len(router_ops) >= 6, f'expected router.* Rust ops, got {wire_ops}'


def test_persistent_jsonl_daemon_reuses_pid_and_respawns_cleanly():
    """The persistent JSON-lines daemon keeps one PID across calls and respawns on reset."""
    p1 = bridge.call('ping', {})
    gen1 = bridge.daemon_generation()
    p2 = bridge.call('ping', {})
    gen2 = bridge.daemon_generation()
    assert p1['ok'] is True and p1['engine'] == 'tofu-channels-router'
    assert p1['pid'] == p2['pid']
    assert gen1 == gen2 and gen1 >= 1

    bridge.reset_daemon()
    p3 = bridge.call('ping', {})
    gen3 = bridge.daemon_generation()
    assert gen3 == gen2 + 1
    assert p3['pid'] != p1['pid']


def test_lock_not_held_during_json_serialization_and_gc_finalizer_safe():
    """`_lock` must NEVER be held across `json.dumps` / `_sanitize_json` / `json.loads`,
    preventing re-entrant deadlocks from cyclic GC `__del__` finalizers."""
    observed_unlocked: list[bool] = []

    class ReentrantPayload:
        def __str__(self) -> str:
            observed_unlocked.append(not bridge._lock.locked())
            nested = bridge.call('ping', {})
            assert nested['ok'] is True
            return 'reentrant-ok'

    res = bridge.call('channels.store.digest', {'value': ReentrantPayload()})
    assert observed_unlocked == [True]
    assert len(res['digest']) == 32

    # Also prove a cyclic object whose `__del__` runs during `gc.collect()` can call
    # `bridge.call(...)` without deadlocking.
    finalized: list[bool] = []

    class CyclicNode:
        def __init__(self):
            self.other = None

        def __del__(self):
            try:
                finalized.append(bridge.call('ping', {})['ok'])
            except Exception:
                finalized.append(False)

    a, b = CyclicNode(), CyclicNode()
    a.other, b.other = b, a
    del a, b
    gc.collect()
    assert finalized and all(finalized)


def test_json_monkeypatch_immunity(monkeypatch):
    """Monkeypatching stdlib `json.dumps` / `json.loads` must NOT break internal RPC framing."""
    def boom(*_args, **_kwargs):
        raise AssertionError('monkeypatched json must not affect internal Rust RPC bridge')

    monkeypatch.setattr(json, 'dumps', boom)
    monkeypatch.setattr(json, 'loads', boom)

    res = bridge.call('ping', {})
    assert res['ok'] is True
    tk = bridge.call('channels.model.parse_thread_key', {'text': 'dx:gid:999'})
    assert tk == {'channel': 'dx', 'kind': 'gid', 'external_id': '999', 'str': 'dx:gid:999'}


def test_cli_single_shot_subcommands_and_fail_closed_unknown_op():
    """Verify standalone `tofu-channels-router-cli` CLI interface works without Python."""
    binary = bridge.resolve_cli_bin()

    ver = subprocess.run([binary, '--version'], capture_output=True, text=True, check=False)
    assert ver.returncode == 0
    assert 'tofu-channels-router-cli' in ver.stdout

    hlp = subprocess.run([binary, '--help'], capture_output=True, text=True, check=False)
    assert hlp.returncode == 0
    assert 'jsonl' in hlp.stdout

    ping = subprocess.run([binary, 'ping'], capture_output=True, text=True, check=False)
    assert ping.returncode == 0
    assert json.loads(ping.stdout)['engine'] == 'tofu-channels-router'

    chan = subprocess.run(
        [binary, 'channels.model.parse_thread_key', '--json', '{"text":"github:Org/Repo#7"}'],
        capture_output=True, text=True, check=False,
    )
    assert chan.returncode == 0
    assert json.loads(chan.stdout) == {
        'channel': 'github', 'kind': 'issue', 'external_id': 'org/repo#7', 'str': 'github:org/repo#7',
    }

    rtr = subprocess.run(
        [binary, 'router.digest_messages.messages'],
        input='{"language":"ja"}\n',
        capture_output=True, text=True, check=False,
    )
    assert rtr.returncode == 0
    parsed = json.loads(rtr.stdout)
    assert parsed['language'] == 'ja' and parsed['messages']['title']

    bad = subprocess.run([binary, 'router.no_such_op'], capture_output=True, text=True, check=False)
    assert bad.returncode != 0
    assert 'unknown operation' in bad.stderr


def test_fail_closed_when_binary_missing_zero_python_fallback(monkeypatch, tmp_path):
    """When `tofu-channels-router-cli` is unavailable, both `lib/channels/` and `lib/router/`
    fail closed with `RuntimeError` — there is NO pure-Python fallback engine."""
    missing = tmp_path / 'nonexistent-tofu-channels-router-cli'
    bridge.set_cli_bin(missing)
    try:
        from lib.channels.model import ThreadKey
        from lib.router.proactive import digest_messages

        with pytest.raises(RuntimeError, match='not executable'):
            ThreadKey.parse('dx:uid:42')
        with pytest.raises(RuntimeError, match='not executable'):
            digest_messages.messages('en')
    finally:
        bridge.set_cli_bin(None)

    # Also verify resolution failure when neither explicit path, PATH, local build, nor auto-build exist.
    monkeypatch.setattr(shutil, 'which', lambda _name: None)
    monkeypatch.setattr(bridge, '_is_exec', lambda _p: False)
    monkeypatch.setattr(bridge, '_auto_build_cli', lambda: '')
    bridge.reset_daemon()
    with pytest.raises(RuntimeError, match='tofu-channels-router-cli binary not found'):
        bridge.call('ping', {})


def test_structural_invariants_zero_libpython_forbid_unsafe_zero_env_knobs():
    """Verify binary zero-libpython linkage, `#![forbid(unsafe_code)]`, standalone workspace,
    zero env knobs in bridge, and untouched `protocol/stdio.py`."""
    binary = bridge.resolve_cli_bin()
    if sys.platform.startswith('linux') and shutil.which('ldd'):
        ldd = subprocess.run(['ldd', binary], capture_output=True, text=True, check=False)
        assert ldd.returncode == 0
        assert 'python' not in ldd.stdout.lower(), f'libpython leaked into binary:\n{ldd.stdout}'

    cargo_toml = (CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-channels-router-cli"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    lib_rs = (CRATE_DIR / 'src' / 'lib.rs').read_text(encoding='utf-8')
    cli_rs = (CRATE_DIR / 'src' / 'bin' / 'tofu_channels_router_cli.rs').read_text(encoding='utf-8')
    assert '#![forbid(unsafe_code)]' in lib_rs
    assert '#![forbid(unsafe_code)]' in cli_rs

    root_cargo = (REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-channels-router' not in root_cargo

    bridge_src = (REPO_ROOT / 'lib' / 'channels' / '_rust_bridge.py').read_text(encoding='utf-8')
    tree = ast.parse(bridge_src)
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id == 'os':
            assert node.attr not in {'environ', 'getenv'}, f'bridge accesses os.{node.attr}'

    stdio_src = (REPO_ROOT / 'lib' / 'channels' / 'protocol' / 'stdio.py').read_text(encoding='utf-8')
    assert 'tofu-channel-stdio-link' in stdio_src
