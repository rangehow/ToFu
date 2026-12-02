#!/usr/bin/env python3
"""Unit tests for the desktop-agent ``--root NAME=PATH`` CLI flag.

The flag is the ONLY supported entry point for declaring share_roots short of
hand-editing the agent config, so the contract under test is:

  * merge semantics (pure): add / update-in-place / order preserved /
    malformed refused / ``~`` expanded / ``=`` inside the path survives;
  * persistence (load-bearing): roots declared via --root land in the agent
    config file and are still there on the NEXT start without the flag —
    drop the save and the second-start test goes RED;
  * main() wiring: run_agent is reached with the flag's roots already in the
    config it reads.

Run:
    PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 pytest tests/desktop/test_desktop_agent_cli.py -q
"""

import json
import os
import subprocess
import sys

import pytest

_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, _REPO_ROOT)

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def _use_built_node(monkeypatch):
    from lib.desktop_wire import node_protocol
    from tests.support.tofu_node import node_binary as built_node_binary

    binary = str(built_node_binary())
    monkeypatch.setattr(
        node_protocol,
        'node_binary',
        lambda explicit=None: binary if explicit is None else str(explicit),
    )


# ══════════════════════════════════════════════════════════
#  1. merge_cli_roots — pure merge semantics
# ══════════════════════════════════════════════════════════

def test_merge_adds_to_empty():
    from lib.desktop_agent.config import merge_cli_roots
    out = merge_cli_roots([], ['app=/code/app'])
    assert out == [{'name': 'app', 'path': '/code/app'}]


def test_merge_accumulates_in_declaration_order():
    from lib.desktop_agent.config import merge_cli_roots
    out = merge_cli_roots([], ['b=/two', 'a=/one'])
    assert [r['name'] for r in out] == ['b', 'a']


def test_merge_same_name_updates_path_keeps_position():
    from lib.desktop_agent.config import merge_cli_roots
    existing = [{'name': 'app', 'path': '/old'}, {'name': 'x', 'path': '/x'}]
    out = merge_cli_roots(existing, ['app=/new'])
    assert out == [{'name': 'app', 'path': '/new'}, {'name': 'x', 'path': '/x'}]


def test_merge_expands_user_home():
    from lib.desktop_agent.config import merge_cli_roots
    out = merge_cli_roots([], ['app=~/code/app'])
    assert out[0]['path'] == os.path.expanduser('~/code/app')
    assert '~' not in out[0]['path']


def test_merge_path_may_contain_equals_sign():
    """Split on the FIRST '=' only — a path holding '=' must survive intact."""
    from lib.desktop_agent.config import merge_cli_roots
    out = merge_cli_roots([], ['app=/code/a=b'])
    assert out[0]['path'] == '/code/a=b'


@pytest.mark.parametrize('bad', ['no-equals-sign', '=noname', 'name=', ''])
def test_merge_malformed_specs_raise(bad):
    from lib.desktop_agent.config import merge_cli_roots
    with pytest.raises(ValueError):
        merge_cli_roots([], [bad])


def test_merge_ignores_junk_existing_entries():
    """A hand-edited config with malformed entries must not crash the merge."""
    from lib.desktop_agent.config import merge_cli_roots
    out = merge_cli_roots(['junk', {'no_name': True}, None], ['app=/a'])
    assert out == [{'name': 'app', 'path': '/a'}]


# ══════════════════════════════════════════════════════════
#  2. Rust tofu-node CLI wiring + persistence (the load-bearing half)
# ══════════════════════════════════════════════════════════

def _run_node_cli(argv, cfg_path):
    """Run the real Rust ``tofu-node`` CLI against an isolated config file."""
    from tests.support.tofu_node import node_command

    env = dict(os.environ, TOFU_DESKTOP_CONFIG=str(cfg_path))
    return subprocess.run(
        node_command(*argv),
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )


def test_main_persists_roots_to_config(tmp_path):
    cfg = tmp_path / 'agent.json'
    root = tmp_path / 'app'
    root.mkdir()
    _run_node_cli(['--root', f'app={root}'], cfg)
    data = json.loads(cfg.read_text(encoding='utf-8'))
    assert data['share_roots'] == [{'name': 'app', 'path': str(root)}]


def test_main_roots_survive_restart_without_flag(tmp_path):
    """PERSISTENCE proof — declare once, restart flagless, roots still there."""
    cfg = tmp_path / 'agent.json'
    root = tmp_path / 'app'
    root.mkdir()
    _run_node_cli(['--root', f'app={root}'], cfg)
    _run_node_cli([], cfg)  # no --root
    data = json.loads(cfg.read_text(encoding='utf-8'))
    assert data['share_roots'] == [{'name': 'app', 'path': str(root)}]


def test_main_second_declaration_updates_not_duplicates(tmp_path):
    cfg = tmp_path / 'agent.json'
    _run_node_cli(['--root', 'app=/old'], cfg)
    _run_node_cli(['--root', 'app=/new'], cfg)
    data = json.loads(cfg.read_text(encoding='utf-8'))
    assert data['share_roots'] == [{'name': 'app', 'path': '/new'}]


def test_main_malformed_root_exits_with_usage_error(tmp_path):
    cfg = tmp_path / 'agent.json'
    proc = _run_node_cli(['--root', 'garbage'], cfg)
    assert proc.returncode == 2
    # Nothing may be persisted on a rejected declaration.
    assert not cfg.exists()


def test_main_run_agent_still_called_and_perms_flow(tmp_path):
    from tests.support.tofu_node import LoopbackNode

    root = tmp_path / 'app'
    root.mkdir()
    with LoopbackNode(
        tmp_path,
        flags=('--allow-write', '--root', f'app={root}'),
    ) as node:
        assert node.polls
        agent = node.polls[-1]['agent']
        assert agent['capabilities']['write'] is True
        assert agent['capabilities']['exec'] is False
        assert agent['share_roots'] == [{'name': 'app', 'path': str(root)}]
