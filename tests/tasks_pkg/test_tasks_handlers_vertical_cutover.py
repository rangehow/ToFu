"""Wave 10C vertical cutover verification for standalone `packages/tofu-tasks-handlers`.

Proves:
  1. Single-path Rust dispatch across all 9 cut-over `lib/tasks_pkg/` subpackages
     (`segments`, `conv_message_builder`, `commit_round`, `tool_display`,
     `stream_handler`, `llm_fallback`, `executor`, `manager`, `handlers`).
  2. Shared canonical bridge module identity (`handlers._rust_bridge is segments._rust_bridge`).
  3. Persistent `tofu-tasks-handlers-cli jsonl` daemon reuse and clean reset.
  4. GC finalization & lock safety (`_lock` is never held across JSON codecs,
     never invoked inside `__del__`).
  5. Direct CLI subcommands (`--help`, `--version`, `version`, `<op> --json`, `jsonl`).
  6. Fail-closed `RuntimeError` when the Rust CLI binary is missing/non-executable.
  7. Zero `libpython` linkage (`ldd`), zero new env knobs, zero `dict(os.environ)`,
     and standalone pure-Rust `Cargo.toml` (`unsafe_code = "forbid"`, `[workspace]`, `rlib` + `bin`).
"""

from __future__ import annotations

import ast
import gc
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]
CRATE_DIR = ROOT / 'packages' / 'tofu-tasks-handlers'


def test_shared_bridge_module_identity_and_binary_resolution():
    from lib.tasks_pkg.handlers import _rust_bridge as handlers_bridge
    from lib.tasks_pkg.segments import _rust_bridge as segments_bridge

    assert handlers_bridge is segments_bridge
    binary = Path(handlers_bridge.resolve_cli_bin())
    assert binary.is_file() and os.access(binary, os.X_OK)


def test_single_path_rust_dispatch_across_all_nine_subpackages(monkeypatch):
    from lib.tasks_pkg.handlers import _rust_bridge

    seen_ops: list[str] = []
    real_dispatch = _rust_bridge._dispatch

    def _spy_dispatch(op, payload=None, *, sanitize=False, strict=False):
        seen_ops.append(op)
        return real_dispatch(op, payload, sanitize=sanitize, strict=strict)

    monkeypatch.setattr(_rust_bridge, '_dispatch', _spy_dispatch)

    # 1. segments
    from lib.tasks_pkg.segments._assemble import record_continuation_prose, record_injected_note
    from lib.tasks_pkg.segments._derive import derive_content
    from lib.tasks_pkg.segments._types import NOTE_KINDS

    assert derive_content([{'type': 'text', 'text': 'hello', 'deliverable': True}]) == 'hello'
    seg_task: dict = {'id': 't-seg-1', 'content': 'hello', 'thinking': ''}
    prose = record_continuation_prose(seg_task, llm_round=1, content='hello', thinking='')
    assert isinstance(prose, dict) and prose['content'] == 'hello'
    valid_kind = sorted(NOTE_KINDS)[0]
    note = record_injected_note(
        seg_task, llm_round=1, kind=valid_kind, text='please focus', action='prompt',
    )
    assert isinstance(note, dict) and note['kind'] == valid_kind

    # 2. conv_message_builder
    from lib.tasks_pkg.conv_message_builder._dedup import _dedup_duplicate_user_messages
    from lib.tasks_pkg.conv_message_builder._transform import _build_assistant_messages

    assert len(_dedup_duplicate_user_messages([{'role': 'user', 'content': 'hi'}])) == 1
    built = _build_assistant_messages({'role': 'assistant', 'content': 'done'})
    assert built == [{'role': 'assistant', 'content': 'done'}]

    # 3. commit_round
    from lib.tasks_pkg.commit_round._commit import _task_round_has_opaque_writer

    assert _task_round_has_opaque_writer({'toolRounds': [{'toolName': 'read_files'}]}) is False
    assert _task_round_has_opaque_writer({'toolRounds': [{'toolName': 'mcp__custom'}]}) is True

    # 4. tool_display
    from lib.tasks_pkg.tool_display._dispatch import tool_round_label
    from lib.tasks_pkg.tool_display._renderers import _WORKFLOW_TOOL_LABELS, _short_url

    assert _short_url('https://example.com/path/to/doc') == 'example.com/path/to/doc'
    assert 'rust' in tool_round_label('web_search', {'query': 'rust'})
    assert 'get_conversation_status' in _WORKFLOW_TOOL_LABELS

    # 5. stream_handler
    from lib.tasks_pkg.stream_handler._canned_greeting import is_canned_greeting_reply
    from lib.tasks_pkg.stream_handler._transport_recovery import _stream_diagnostics

    assert is_canned_greeting_reply('Here is the exact diff in foo.py', []) is False
    diag = _stream_diagnostics({'trace_id': 'tr-1', 'stream_elapsed_ms': 42})
    assert diag[0] == 'tr-1'

    # 6. llm_fallback
    from lib.tasks_pkg.llm_fallback._switch import _history_digest, retry_primary_for_messages

    digest = _history_digest([{'role': 'user', 'content': 'hi'}])
    assert isinstance(digest, str) and len(digest) >= 16
    assert retry_primary_for_messages({}, [{'role': 'user', 'content': 'hi'}]) is True

    # 7. executor
    from lib.tasks_pkg.executor._effects import http_retry_after_action
    from lib.tasks_pkg.executor._execute import _ledger_phase

    assert _ledger_phase({}, 'executing') == 'executing'
    assert '30' in http_retry_after_action('30')

    # 8. manager
    from lib.tasks_pkg.manager._events import (
        _assign_message_ids,
        _strip_base64_for_snapshot,
        begin_live_text_paragraph,
        find_message_by_id,
    )

    msgs = [{'role': 'user', 'content': 'hi'}]
    assert _assign_message_ids(msgs) is True
    idx, found = find_message_by_id(msgs, msgs[0]['_msgId'])
    assert idx == 0 and found is msgs[0]
    assert _strip_base64_for_snapshot(msgs)
    para_task: dict = {'content': 'first paragraph', 'thinking': ''}
    sep = begin_live_text_paragraph(para_task)
    assert sep.get('content') == '\n\n'

    # 9. handlers
    from lib.tasks_pkg.handlers._read_gate import _collect_target_paths
    from lib.tasks_pkg.handlers.tool_gateway import _schema_name
    from lib.tasks_pkg.handlers.tool_result_artifacts import _mime_ext

    assert _collect_target_paths('apply_diff', {'path': 'src/lib.rs'}) == ['src/lib.rs']
    assert _schema_name({'function': {'name': 'read_files'}}) == 'read_files'
    assert _mime_ext('image/png') == 'png'

    domains_hit = {op.split('.', 1)[0] for op in seen_ops if '.' in op}
    expected_domains = {
        'segments',
        'conv_message_builder',
        'commit_round',
        'tool_display',
        'stream_handler',
        'llm_fallback',
        'executor',
        'manager',
        'handlers',
    }
    assert expected_domains.issubset(domains_hit), (
        f'Missing Rust domain calls: {expected_domains - domains_hit}'
    )


def test_persistent_jsonl_daemon_reuse_and_reset():
    from lib.tasks_pkg.handlers import _rust_bridge

    info1 = _rust_bridge.call('version', {})
    gen1 = _rust_bridge.daemon_generation()
    assert info1['crate'] == 'tofu-tasks-handlers'
    assert gen1 >= 1

    info2 = _rust_bridge.call('version', {})
    gen2 = _rust_bridge.daemon_generation()
    assert gen2 == gen1
    assert info2['requests_served'] == info1['requests_served'] + 1

    _rust_bridge.reset_daemon()
    info3 = _rust_bridge.call('version', {})
    gen3 = _rust_bridge.daemon_generation()
    assert gen3 == gen2 + 1
    assert info3['requests_served'] == 1


def test_gc_finalization_and_lock_safety(monkeypatch):
    """`_lock` must never be held across JSON encoding or decoding."""
    from lib.tasks_pkg.segments import _rust_bridge

    lock_was_free_during_dumps = []
    lock_was_free_during_loads = []

    class _FinalizerProbe:
        def __del__(self):
            acquired = _rust_bridge._lock.acquire(blocking=False)
            if acquired:
                _rust_bridge._lock.release()
            lock_was_free_during_loads.append(acquired)

    orig_dumps = _rust_bridge._JSON_DUMPS
    orig_loads = _rust_bridge._JSON_LOADS

    def _wrapped_dumps(*args, **kwargs):
        acquired = _rust_bridge._lock.acquire(blocking=False)
        if acquired:
            _rust_bridge._lock.release()
        lock_was_free_during_dumps.append(acquired)
        return orig_dumps(*args, **kwargs)

    def _wrapped_loads(*args, **kwargs):
        probe = _FinalizerProbe()
        del probe
        gc.collect()
        return orig_loads(*args, **kwargs)

    monkeypatch.setattr(_rust_bridge, '_JSON_DUMPS', _wrapped_dumps)
    monkeypatch.setattr(_rust_bridge, '_JSON_LOADS', _wrapped_loads)

    res = _rust_bridge.call('tool_display.one_line', {'text': 'gc\n  safe'})
    assert res == 'gc safe'
    assert lock_was_free_during_dumps and all(lock_was_free_during_dumps)
    assert lock_was_free_during_loads and all(lock_was_free_during_loads)


def test_cli_subcommands_and_jsonl_protocol():
    from lib.tasks_pkg.handlers import _rust_bridge

    cli = _rust_bridge.resolve_cli_bin()

    help_proc = subprocess.run([cli, '--help'], capture_output=True, text=True, check=False)
    assert help_proc.returncode == 0
    assert 'jsonl' in help_proc.stdout

    ver_flag = subprocess.run([cli, '--version'], capture_output=True, text=True, check=False)
    assert ver_flag.returncode == 0
    assert 'tofu-tasks-handlers-cli' in ver_flag.stdout

    ver_op = subprocess.run([cli, 'version'], capture_output=True, text=True, check=False)
    assert ver_op.returncode == 0
    ver_data = json.loads(ver_op.stdout)
    assert ver_data['crate'] == 'tofu-tasks-handlers'
    assert len(ver_data['domains']) == 9

    single = subprocess.run(
        [cli, 'segments.derive_content', '--json', json.dumps({'segments': [{'type': 'text', 'text': 'ok', 'deliverable': True}]})],
        capture_output=True,
        text=True,
        check=False,
    )
    assert single.returncode == 0
    assert json.loads(single.stdout) == 'ok'

    jsonl_in = '\n'.join([
        json.dumps({'id': 1, 'op': 'handlers.mime_ext', 'payload': {'mime': 'image/webp'}}),
        json.dumps({'id': 2, 'op': 'does.not.exist', 'payload': {}}),
    ]) + '\n'
    jsonl_proc = subprocess.run(
        [cli, 'jsonl'], input=jsonl_in, capture_output=True, text=True, check=False,
    )
    assert jsonl_proc.returncode == 0
    lines = [json.loads(line) for line in jsonl_proc.stdout.strip().splitlines()]
    assert len(lines) == 2
    assert lines[0] == {'ok': True, 'result': 'webp', 'id': 1}
    assert lines[1]['ok'] is False and lines[1]['id'] == 2


def test_fail_closed_when_cli_binary_missing():
    from lib.tasks_pkg.handlers import _rust_bridge

    prev_explicit = _rust_bridge._explicit_bin
    try:
        _rust_bridge.set_cli_bin('/nonexistent/tofu-tasks-handlers-cli-missing')
        with pytest.raises(RuntimeError, match='not executable'):
            _rust_bridge.call('version', {})
    finally:
        _rust_bridge.set_cli_bin(prev_explicit or None)
    # Restored bridge still works cleanly.
    assert _rust_bridge.call('version', {})['crate'] == 'tofu-tasks-handlers'


def test_zero_libpython_linkage_and_bridge_invariants():
    from lib.tasks_pkg.handlers import _rust_bridge

    cli = _rust_bridge.resolve_cli_bin()
    if sys.platform.startswith('linux') and shutil.which('ldd'):
        proc = subprocess.run(['ldd', cli], capture_output=True, text=True, check=False)
        assert proc.returncode == 0
        assert 'python' not in proc.stdout.lower(), f'Unexpected libpython linkage:\n{proc.stdout}'

    for rel in (
        'lib/tasks_pkg/segments/_rust_bridge.py',
        'lib/tasks_pkg/handlers/_rust_bridge.py',
    ):
        tree = ast.parse((ROOT / rel).read_text(encoding='utf-8'), filename=rel)
        for node in ast.walk(tree):
            if isinstance(node, ast.Attribute):
                assert node.attr not in ('environ', 'getenv'), (
                    f'{rel} must not read environment variables via .{node.attr}'
                )
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                assert node.name != '__del__', f'{rel} must never define __del__'

    cargo_toml = (CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-tasks-handlers-cli"' in cargo_toml
    assert (CRATE_DIR / 'Cargo.lock').is_file()
