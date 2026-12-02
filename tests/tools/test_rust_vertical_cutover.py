"""Vertical-cutover verification for standalone pure-Rust `packages/tofu-tools`.

Proves:
  1. Single-path Rust execution across all 29 cutover `lib/tools/` modules via
     the persistent `tofu-tools-cli jsonl` daemon (reusing one process, zero
     Python fallback).
  2. Fail-closed `RuntimeError` when `tofu-tools-cli` is unavailable.
  3. Direct CLI subcommands (`version`, `canonicalize`, `mfjs`, `sanitize`,
     `search`, `validate`, `meta`, `todo`, `project-result`, `audit`) and
     `jsonl` RPC framing (including typed errors).
  4. Zero `libpython` linkage in the compiled `tofu-tools-cli` binary.
"""

from __future__ import annotations

import json
from pathlib import Path
import shutil
import subprocess
import sys
from types import SimpleNamespace

import pytest

from lib.tools import _rust_bridge

pytestmark = pytest.mark.unit


def _run_cli(*args: str, stdin_text: str | None = None) -> subprocess.CompletedProcess[str]:
    binary = _rust_bridge.resolve_cli_bin()
    return subprocess.run(
        [binary, *args],
        input=stdin_text,
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )


def test_cli_subcommands_end_to_end():
    ver = json.loads(_run_cli('version').stdout)
    assert ver['crate'] == 'tofu-tools'
    assert ver['engine'] == 'pure-rust'
    assert ver['libpython'] is False

    canon = json.loads(
        _run_cli(
            'canonicalize',
            '--json',
            json.dumps({
                'tool': {
                    'function': {
                        'parameters': {'properties': {'x': {'type': 'string'}}, 'type': 'object'},
                        'name': 'demo',
                    },
                    'type': 'function',
                }
            }),
        ).stdout
    )
    assert canon['changed'] is True
    assert list(canon['tool'])[:2] == ['type', 'function']
    assert list(canon['tool']['function'])[:2] == ['name', 'parameters']
    assert list(canon['tool']['function']['parameters'])[:2] == ['type', 'properties']

    mfjs = json.loads(
        _run_cli(
            'mfjs',
            '--json',
            json.dumps({
                'schema': {
                    'type': 'object',
                    'properties': {'n': {'type': 'integer', 'minimum': 1, 'maximum': 10}},
                    'required': ['n'],
                }
            }),
        ).stdout
    )
    assert mfjs['error'] == ''
    assert 'minimum' not in mfjs['schema']['properties']['n']
    assert len(mfjs['repairs']) == 2

    sanitized = json.loads(
        _run_cli(
            'sanitize',
            '--json',
            json.dumps({
                'kimi': True,
                'tools': [
                    {
                        'function': {
                            'name': 'demo_tool',
                            'description': 'Demo',
                            'parameters': {
                                'type': 'object',
                                'properties': {'count': {'type': 'integer', 'minimum': 1}},
                            },
                        }
                    },
                    None,
                ],
            }),
        ).stdout
    )
    assert len(sanitized['tools']) == 1
    assert sanitized['tools'][0]['type'] == 'function'
    assert len(sanitized['offenders']) == 1

    search = json.loads(
        _run_cli(
            'search',
            '--json',
            json.dumps({
                'query': 'slides presentation deck',
                'catalog': [
                    {
                        'type': 'function',
                        'function': {
                            'name': 'create_slides',
                            'description': 'Build slide deck presentations',
                            'parameters': {'type': 'object', 'properties': {'title': {'type': 'string'}}},
                        },
                    }
                ],
            }),
        ).stdout
    )
    assert search['status'] == 'ok'
    assert search['items'][0]['name'] == 'create_slides'

    validated = json.loads(
        _run_cli(
            'validate',
            '--json',
            json.dumps({
                'tool_name': 'demo',
                'value': {'x': 'hello'},
                'documents_by_name': {
                    'demo': {
                        'contractVersion': 'tofu.tool-contract/v2',
                        'name': 'demo',
                        'arguments_schema': {
                            'type': 'object',
                            'properties': {'x': {'type': 'string'}},
                            'required': ['x'],
                            'additionalProperties': False,
                        },
                    }
                },
            }),
        ).stdout
    )
    assert validated == {'x': 'hello'}

    meta = json.loads(
        _run_cli(
            'meta',
            '--json',
            json.dumps({
                'fn_name': 'run_command',
                'fn_args': {'command': 'echo ok'},
                'tool_content': '$ echo ok\nok\n[exit code: 0]\n',
            }),
        ).stdout
    )
    assert meta['badge'] == 'done'
    assert meta['exitCode'] == '0'

    todo = json.loads(
        _run_cli(
            'todo',
            '--json',
            json.dumps({
                'current_state': None,
                'fn_args': {
                    'todos': [{'content': 'Ship Rust engine', 'status': 'in_progress'}],
                    'explanation': 'Phase 5',
                },
            }),
        ).stdout
    )
    assert todo['rejected'] is False
    assert todo['state']['update_count'] == 1

    projected = json.loads(
        _run_cli(
            'project-result',
            '--json',
            json.dumps({
                'tool_name': 'spawn_agents',
                'source': json.dumps({
                    'status': 'async_launched',
                    'swarm_key': 'sw_1',
                    'agents': [{'id': 'a1', 'objective': 'huge prompt text'}],
                }),
            }),
        ).stdout
    )
    assert 'huge prompt text' not in projected
    assert '"id":"a1"' in projected

    audited = json.loads(
        _run_cli(
            'audit',
            '--json',
            json.dumps({'content': '{"contractVersion":"tofu.tool-result/v2","status":"ok"}'}),
        ).stdout
    )
    assert 'internal_envelope_leak' in audited['findings']


def test_jsonl_subcommand_direct_protocol_and_typed_errors():
    requests = '\n'.join([
        json.dumps({'id': 1, 'op': 'version', 'payload': {}}),
        json.dumps({
            'id': 2,
            'op': 'validate_tool_arguments_from_documents',
            'payload': {'documents_by_name': {}, 'tool_name': 'missing', 'value': {}},
        }),
        json.dumps({
            'id': 3,
            'op': 'catalog_search_arguments',
            'payload': {'args': []},
        }),
        json.dumps({
            'id': 4,
            'op': 'validate_custom_tool_spec',
            'payload': {'raw': 'bad', 'idx': 0, 'builtins': [], 'allow_sandbox': False},
        }),
        json.dumps({'id': 5, 'op': 'unknown_op_xyz', 'payload': {}}),
    ]) + '\n'
    proc = _run_cli('jsonl', stdin_text=requests)
    lines = [json.loads(line) for line in proc.stdout.strip().splitlines()]
    assert len(lines) == 5
    assert lines[0]['ok'] is True and lines[0]['id'] == 1
    assert lines[1]['ok'] is False and lines[1]['error_type'] == 'ToolContractError'
    assert lines[1]['code'] == 'tool_contract_unavailable'
    assert lines[2]['ok'] is False and lines[2]['error_type'] == 'ProgramExecutionError'
    assert lines[2]['code'] == 'invalid_search_arguments'
    assert lines[3]['ok'] is False and lines[3]['error_type'] == 'CustomToolError'
    assert lines[4]['ok'] is False and lines[4]['error_type'] == 'ValueError'


def test_persistent_jsonl_daemon_reuses_single_process():
    from lib.tools import contracts, gateway, meta, moonshot_schema, todo, wire_schema

    _ = gateway.search_tools_schema()
    gen_before = _rust_bridge.daemon_generation()
    assert gen_before >= 1

    assert wire_schema.canonicalize_tool_definition({'type': 'function', 'function': {'name': 'a'}})['type'] == 'function'
    assert moonshot_schema.mfjs_schema_error({'type': 'object'}) == ''
    assert contracts.shorten_display_text('hello world example', 12) == 'hello world…'
    assert meta.build_project_tool_meta('read_files', {'path': 'a.py'}, 'File: a.py\n1|ok')['fetched'] is True
    assert todo.render_todo_list([{'content': 'step', 'status': 'completed'}]) == '- [x] step'

    assert _rust_bridge.daemon_generation() == gen_before


def test_fail_closed_when_explicit_binary_is_missing():
    from lib.tools import contracts, gateway, meta, moonshot_schema, todo, wire_schema

    try:
        _rust_bridge.set_cli_bin('/nonexistent/path/to/tofu-tools-cli')
        with pytest.raises(RuntimeError, match='not executable'):
            wire_schema.canonicalize_tool_definition({'type': 'function'})
        with pytest.raises(RuntimeError, match='not executable'):
            moonshot_schema.mfjs_schema_error({'type': 'object'})
        with pytest.raises(RuntimeError, match='not executable'):
            contracts.shorten_display_text('abc', 2)
        with pytest.raises(RuntimeError, match='not executable'):
            gateway.search_tools_schema()
        with pytest.raises(RuntimeError, match='not executable'):
            meta.build_project_tool_meta('read_files', {}, 'ok')
        with pytest.raises(RuntimeError, match='not executable'):
            todo.render_todo_list([])
    finally:
        _rust_bridge.set_cli_bin(None)

    # Confirm recovery after clearing override.
    assert gateway.search_tools_schema()['function']['name'] == 'search_tools'


def test_fail_closed_when_all_discovery_paths_disabled(monkeypatch):
    from lib.tools import gateway, result_surfaces

    _rust_bridge.set_cli_bin(None)
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge, '_auto_build_cli', lambda: '')
    monkeypatch.setattr(_rust_bridge, '_is_exec', lambda _p: False)
    monkeypatch.setattr(shutil, 'which', lambda *_a, **_kw: None)
    with _rust_bridge._lock:
        _rust_bridge._close_daemon_locked()

    with pytest.raises(RuntimeError, match='tofu-tools-cli binary not found'):
        gateway.search_tools_schema()
    with pytest.raises(RuntimeError, match='tofu-tools-cli binary not found'):
        result_surfaces.result_policy('poll')


def test_cutover_modules_route_exclusively_through_rust_bridge(monkeypatch):
    from lib.tools import (
        artifact_result_projection,
        background_guidance,
        code_api,
        contracts,
        direct_wire,
        disclosure_state,
        discovery_vocabulary,
        effect_recovery,
        execution_deadlines,
        gateway,
        gateway_result_projection,
        mcp_exposure,
        meta,
        moonshot_schema,
        process_environment,
        program_contract,
        programmatic,
        restart_effect_class,
        result_envelope,
        result_projection,
        result_projection_text,
        result_surfaces,
        routing,
        todo,
        tool_cache_retention,
        tool_env,
        user_action,
        wire_schema,
    )
    from lib.tools.registry import _plugins

    seen_ops: list[str] = []
    real_call = _rust_bridge.call

    def spy_call(op: str, payload=None, *, sanitize: bool = False, strict: bool = False):
        seen_ops.append(op)
        return real_call(op, payload, sanitize=sanitize, strict=strict)

    monkeypatch.setattr(_rust_bridge, 'call', spy_call)

    wire_schema.canonicalize_tool_definition({'type': 'function', 'function': {'name': 'a'}})
    moonshot_schema.mfjs_schema_error({'type': 'object'})
    mcp_exposure.is_mcp_tool_name('mcp__srv__tool')
    direct_wire.declared_direct_names(['read_files'])
    execution_deadlines.declared_wait_seconds({
        'function': {'name': 'poll', 'parameters': {'properties': {'wait_s': {'type': 'integer', 'maximum': 30}}}}
    })
    effect_recovery.effect_recovery_policy({}, 'read_files')
    code_api._type({'type': 'string'})
    contracts.shorten_display_text('hello world', 8)
    discovery_vocabulary.route_capability_aliases('image')
    routing.routed_native_spec_keys(SimpleNamespace(messages=[], cfg={}))
    disclosure_state.schema_fingerprint({'type': 'object'})
    background_guidance.result_controls([])
    gateway.search_tools_schema()
    result_projection_text.text_section('output', 'hello')
    result_projection.is_file_read_projection([{'type': 'file_read/v1'}])
    artifact_result_projection.project_artifact_result('read_tool_artifact', '{}')
    gateway_result_projection.project_gateway_result('execute_tools', '{}')
    result_envelope.tool_error_next_action('')
    result_surfaces.result_policy('poll')
    meta.build_project_tool_meta('read_files', {'path': 'a.py'}, 'ok')
    todo.render_todo_list([{'content': 'x', 'status': 'pending'}])
    programmatic.programmatic_output_schema()
    program_contract.program_backend({'backend': 'local_javascript'})
    user_action.requirement_scope('read_files', {})
    process_environment._is_sensitive_inherited_env('GITHUB_TOKEN')
    restart_effect_class._inside('/repo/a', '/repo')
    tool_cache_retention.invokes_package_installer('uv pip install foo')
    tool_env._require_handoff_id('abc', field='id', max_chars=16)
    _plugins._parse_plugin_spec('alpha,beta')

    expected_ops = {
        'canonicalize_tool_definition',
        'mfjs_schema_error',
        'is_mcp_tool_name',
        'declared_direct_names',
        'declared_wait_seconds',
        'effect_recovery_policy',
        'code_api_type',
        'shorten_display_text',
        'route_capability_aliases',
        'routed_native_spec_keys',
        'schema_fingerprint',
        'result_controls',
        'search_tools_schema',
        'text_section',
        'is_file_read_projection',
        'project_artifact_result',
        'project_gateway_result',
        'tool_error_next_action',
        'result_policy',
        'build_project_tool_meta',
        'render_todo_list',
        'programmatic_output_schema',
        'program_backend',
        'requirement_scope',
        'is_sensitive_inherited_env',
        'path_inside_root',
        'invokes_package_installer',
        'require_handoff_id',
        'parse_plugin_spec',
    }
    assert expected_ops <= set(seen_ops)


@pytest.mark.skipif(not sys.platform.startswith('linux') or not shutil.which('ldd'),
                    reason='ldd check is Linux-specific')
def test_cli_binary_has_zero_libpython_linkage():
    binary = Path(_rust_bridge.resolve_cli_bin())
    out = subprocess.run(['ldd', str(binary)], capture_output=True, text=True, check=False)
    combined = (out.stdout or '') + (out.stderr or '')
    assert 'python' not in combined.lower(), f'unexpected libpython linkage: {combined}'
