"""Vertical cutover invariants for single-path pure-Rust `lib/llm_dispatch/`."""
from __future__ import annotations

import json
from pathlib import Path
import re
import subprocess

import pytest

from lib.llm_dispatch import _rust_bridge

pytestmark = pytest.mark.unit

_LIB_DIR = Path(__file__).resolve().parents[2] / 'lib' / 'llm_dispatch'


def test_zero_dual_python_fallbacks_remain_in_lib_llm_dispatch():
    forbidden = re.compile(
        r'\bimport\s+tofu_llm_dispatch\b'
        r'|\bfrom\s+tofu_llm_dispatch\b'
        r'|\bdef\s+_python_[a-zA-Z0-9_]+\b'
    )
    offenders: dict[str, list[str]] = {}
    for py_file in sorted(_LIB_DIR.rglob('*.py')):
        matches = forbidden.findall(py_file.read_text(encoding='utf-8'))
        if matches:
            offenders[str(py_file.relative_to(_LIB_DIR))] = matches
    assert offenders == {}


def test_rust_bridge_version_and_persistent_daemon_generation():
    info = _rust_bridge.call('version')
    assert info['crate'] == 'tofu-llm-dispatch'
    assert info['engine'] == 'pure-rust'
    gen = _rust_bridge.daemon_generation()
    assert gen >= 1
    assert _rust_bridge.call('url_normalize_base', {
        'url': 'https://api.openai.com/v1/chat/completions/',
    }) == 'https://api.openai.com/v1'
    assert _rust_bridge.daemon_generation() == gen


def test_rust_bridge_fails_closed_when_explicit_binary_is_missing(tmp_path):
    missing = tmp_path / 'does-not-exist-tofu-llm-dispatch-cli'
    _rust_bridge.set_cli_bin(missing)
    try:
        with pytest.raises(RuntimeError, match='not executable'):
            _rust_bridge.call('version')
    finally:
        _rust_bridge.set_cli_bin(None)
    # Recovers cleanly once override is cleared.
    assert _rust_bridge.call('version')['crate'] == 'tofu-llm-dispatch'


def test_live_slot_pool_handle_recreates_across_a_daemon_restart(tmp_path):
    """A binary switch restarts the daemon; live Rust handles must self-heal.

    The Python object retains the authoritative membership, so a stale Rust
    handle must be recreated in the new generation rather than surfacing
    ``unknown slot_pool handle`` on the next dispatch.
    """
    from lib.llm_dispatch.slot import Slot
    from lib.llm_dispatch.slot_pool import SlotPool

    pool = SlotPool([
        Slot(key_name='restart-a', api_key='sk-a', model='wire-alpha',
             capabilities={'text'}, provider_id='provider-a'),
        Slot(key_name='restart-b', api_key='sk-b', model='wire-alpha',
             capabilities={'text'}, provider_id='provider-a'),
    ])
    before = pool.copy()
    assert len(before) == 2

    missing = tmp_path / 'does-not-exist-tofu-llm-dispatch-cli'
    _rust_bridge.set_cli_bin(missing)
    try:
        with pytest.raises(RuntimeError, match='not executable'):
            _rust_bridge.call('version')
    finally:
        _rust_bridge.set_cli_bin(None)

    assert _rust_bridge.call('version')['crate'] == 'tofu-llm-dispatch'
    assert pool.copy() == before


def test_direct_cli_subcommand_invocation_produces_valid_json():
    cli_bin = _rust_bridge.resolve_cli_bin()
    proc = subprocess.run(
        [str(cli_bin), 'url_is_local_endpoint', '--json', json.dumps({
            'url': 'http://127.0.0.1:11434/v1',
            'cidrs': [],
        })],
        capture_output=True,
        text=True,
        check=True,
    )
    assert json.loads(proc.stdout.strip()) is True
