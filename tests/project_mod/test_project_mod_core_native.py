"""Native core parity for the Wave 18 run/read/write/lease core moves.

The planners these tests exercise are Rust-owned; Python keeps only the
transport that owns the live subprocess, descriptors and durable journal. Each
test pins the bridge contract and the Python wrapper shape so a future edit
cannot quietly reintroduce a second implementation.
"""
from __future__ import annotations

import base64
import inspect

import pytest

from lib.project_mod import _rust_bridge, run_command
from lib.project_mod.write_tools import _ops

pytestmark = pytest.mark.unit


def _b64(data: bytes) -> str:
    return base64.b64encode(data).decode('ascii')


def test_capture_stream_bounds_and_redacts_in_rust():
    pairs = [[_b64(b'SECRET123'), _b64(b'[redacted credential: API]')]]
    handle = _rust_bridge.call('rc_capture_new', {'limit': 100, 'pairs_b64': pairs})
    _rust_bridge.call('rc_capture_append', {
        'handle': handle, 'chunk_b64': _b64(b'tok=SECR')})
    _rust_bridge.call('rc_capture_append', {
        'handle': handle, 'chunk_b64': _b64(b'ET123!')})
    rendered = base64.b64decode(
        _rust_bridge.call('rc_capture_render', {'handle': handle})).decode()
    assert rendered == 'tok=[redacted credential: API]!'
    _rust_bridge.call('rc_capture_free', {'handle': handle})

    small = _rust_bridge.call('rc_capture_new', {'limit': 10, 'pairs_b64': pairs})
    _rust_bridge.call('rc_capture_append', {
        'handle': small, 'chunk_b64': _b64(b'0123456789abc')})
    rendered = base64.b64decode(
        _rust_bridge.call('rc_capture_render', {'handle': small})).decode()
    assert '… [stream capture truncated: 13 bytes total] …' in rendered
    assert rendered.startswith('0123456') and rendered.endswith('abc')
    _rust_bridge.call('rc_capture_free', {'handle': small})


def test_python_capture_wrapper_holds_no_python_bounding_state():
    source = inspect.getsource(run_command._BoundedCommandStream)
    assert 'head_limit' not in source
    assert 'tail_limit' not in source
    assert source.count('_rust_bridge.call') == 4

    values = run_command._CredentialValues(
        {'SECRET123': '[redacted credential: API]'})
    token = run_command._injected_credentials.set(values)
    try:
        stream = run_command._BoundedCommandStream(10)
        stream.append(b'0123456789')
        assert stream.render() == b'0123456789'
        stream.append(b'abc')
        rendered = stream.render().decode()
        assert rendered.startswith('0123456')
        assert '… [stream capture truncated: 13 bytes total] …' in rendered
        assert rendered.endswith('abc')
        # Repeated renders are non-destructive: the interactive stdin prompt
        # reads the capture while the command is still running.
        assert stream.render() == rendered.encode()
        stream.close()
    finally:
        run_command._injected_credentials.reset(token)


def test_credential_pairs_are_prepared_and_ordered_by_rust():
    res = _rust_bridge.call('rc_credential_markers', {
        'credential_env': {'Z_TOKEN': 'longer-secret', 'A_TOKEN': 'short'},
    })
    assert res['markers'] == {
        'longer-secret': '[redacted credential: Z_TOKEN]',
        'short': '[redacted credential: A_TOKEN]',
    }
    assert [value for value, _ in res['text_pairs']] == ['longer-secret', 'short']
    assert base64.b64decode(res['b64_pairs'][0][0]) == b'longer-secret'
    assert base64.b64decode(res['b64_pairs'][0][1]) == (
        b'[redacted credential: Z_TOKEN]')


def test_group_warning_parsing_is_rust_owned():
    source = inspect.getsource(run_command.split_group_warnings)
    assert 're.compile' not in source and '_rust_bridge.call' in source

    body, warnings = run_command.split_group_warnings(
        'out\n[warning process-group-lingering-stopped: x]\n[exit code: 1]')
    assert body == 'out\n[exit code: 1]'
    assert warnings == ['warning process-group-lingering-stopped: x']

    body, warnings = run_command.split_group_warnings(
        'out\n[warning process-group-retirement-incomplete: y]\n'
        '[Command timed out]\n[exit code: -1]\n')
    assert body == 'out\n[Command timed out]\n[exit code: -1]\n'
    assert warnings == ['warning process-group-retirement-incomplete: y']


def test_retirement_warning_text_is_rendered_by_rust():
    text = _rust_bridge.call('rc_format_retirement_incomplete', {'pgid': 321})
    assert text.startswith('warning process-group-retirement-incomplete: ')
    assert 'process group 321' in text
    assert '`pgrep -a -g 321`' in text
    assert text.endswith('before relying on files they hold.')


def test_network_probe_source_replacement_is_rust_owned():
    assert _rust_bridge.call('rc_network_probe_execution_source', {
        'command': 'echo X', 'original': None, 'planned': 'curl -q X',
    }) == 'curl -q X'
    assert _rust_bridge.call('rc_network_probe_execution_source', {
        'command': 'echo X', 'original': 'X', 'planned': 'Y',
    }) == 'echo Y'
    assert _rust_bridge.call('rc_network_probe_execution_source', {
        'command': 'X X', 'original': 'X', 'planned': 'Y',
    }) is None
    assert _rust_bridge.call('rc_network_probe_execution_source', {
        'command': 'echo X', 'original': 'Y', 'planned': 'Z',
    }) is None


def test_write_salvage_note_is_rendered_by_rust(tmp_path, monkeypatch):
    monkeypatch.setattr(_ops, '_salvage_root', lambda: str(tmp_path / 'salvage'))
    note = _ops._salvage_note('payload\n', 'src/x.py')
    assert note.startswith(' Your content (8 bytes) was NOT lost — it was staged to ')
    assert 'run_command(command="mv \'' in note
    assert 'Or retry write_file with a corrected path and the full content.' in note
    source = inspect.getsource(_ops._salvage_note)
    assert 'Your content' not in source and '_salvage_staging' in source
    assert '_rust_bridge.call' in inspect.getsource(_ops._salvage_staging)
