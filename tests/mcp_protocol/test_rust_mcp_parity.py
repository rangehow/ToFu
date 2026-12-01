"""The Rust MCP client (packages/tofu-mcp) call-path and execution-plane relay contract tests.

Connects to the recorded MCP session (tests/fixtures/mcp_sessions) through a
``hope-mcp``-named launcher and drives ``RustMCPBridge`` / ``tofu-mcp-host``
directly: the owner Hope queue guard (refusal before any send, fail closed on
the contract default, audit record), result projection, failure categories,
deadlines and the degraded fast-fail, replay after a dead transport,
cancellation, the catalog, the stdio environment, redaction, argument coercion,
and the execution-host relay (an unchanged Python ``RelayedMCPBridge`` against
the Rust relay owner).
"""
from __future__ import annotations

import hashlib
import json
import os
import signal
import subprocess
import sys
import threading
import time
from concurrent.futures import CancelledError
from pathlib import Path

import pytest

from tests.mcp_protocol.rust_parity_support import (  # noqa: F401 - fixtures
    ROOT, mcp_host_binary, outcome as _outcome, rust_host, scene,
)
__all__ = ['mcp_host_binary', 'rust_host', 'scene']

pytestmark = pytest.mark.unit

COVERS: dict[str, list[str]] = {
    'test_mcp_bridge_relay.py': [
        'test_a_shard_sees_exactly_the_owners_catalog_and_grants_on_rust',
        'test_get_bridge_in_a_shard_relays_to_rust_owner',
        'test_a_relayed_call_runs_once_and_keeps_its_result_and_failure_kind_on_rust',
        'test_a_server_killed_mid_call_is_a_transport_failure_never_replayed_on_rust',
        'test_a_shard_killed_mid_call_withdraws_the_owners_call_on_rust',
        'test_execution_host_restart_with_shards_alive_on_rust',
        'test_twenty_sessions_across_shards_reach_one_server_set_on_rust',
        'test_an_npm_cache_launcher_holds_the_cache_until_its_handshake_on_rust',
        'test_python_relayed_bridge_reaches_the_rust_relay_owner',
    ],
}

RETIRED_COVERS: dict[str, list[str]] = {
    'test_hope_mcp_queue_policy_boundary.py': [
        'test_m17_submission_is_refused_before_the_call_on_rust',
        'test_every_submission_shape_with_m17_is_refused',
        'test_allowed_queues_reach_the_server_unchanged_on_rust',
        'test_refusal_is_audited_with_queue_and_caller_on_rust',
        'test_missing_or_invalid_policy_fails_closed_on_m17_on_rust',
        'test_policy_file_is_the_single_source_on_rust',
        'test_submission_with_no_resolvable_queue_is_unresolved_on_rust',
        'test_hope_mcp_under_another_name_is_guarded_and_other_servers_are_not',
    ],
    'test_hope_queue_policy_bridge.py': [
        'test_meta_reaches_the_server_without_changing_arguments_on_rust',
    ],
}

M17 = 'root.hldy_training_cluster.your-user.h910c_m17_public'
H800 = 'root.hldy_training_cluster.your-user.h800_elastic'
OTHER_BAN = 'root.hldy_training_cluster.your-user.h910c_training_data'
ENTRY = {'id': 'm17', 'queue': M17, 'since': '2026-11-13T11:01+08:00',
         'reason': 'queue admin asked for release; owner decision'}


def _policy(*entries):
    return json.dumps({'version': 1, 'off_limits': list(entries)})


class RustClient:
    """One recorded session connected through ``RustMCPBridge``."""

    def __init__(self, scene, host, *, server='hope', launcher='hope-mcp', timeout=None):
        from lib.mcp.rust_host import RustMCPBridge
        self.scene = scene
        self.server = server
        extra = {} if timeout is None else {'timeout': timeout}
        self.host = host
        self.rs = RustMCPBridge(host, 1)
        self.rs.connect_server(server, {'command': scene.launcher(f'rs-{server}', launcher), **extra})

    def calls(self, tool=None):
        return [_application_params(params) for params in self.scene.calls(f'rs-{self.server}')
                if tool is None or params['name'] == tool]

    def call(self, tool, arguments, **options):
        name = f'mcp__{self.server}__{tool}'
        return _outcome(lambda: self.rs.call_tool(name, dict(arguments), **options))

    def close(self):
        self.rs.disconnect_all()


def _application_meta(meta):
    """Request ``_meta`` minus the protocol keys rmcp adds on every 2026-07-28 request."""
    return {key: value for key, value in (meta or {}).items()
            if not key.startswith('io.modelcontextprotocol/') and key != 'progressToken'}


def _application_params(params):
    params = dict(params)
    meta = _application_meta(params.pop('_meta', None))
    if meta:
        params['_meta'] = meta
    return params


@pytest.fixture
def client(scene, rust_host):
    made = RustClient(scene, rust_host)
    yield made
    made.close()


# ── owner Hope queue guard (retired test_hope_mcp_queue_policy_boundary.py) ──

def _workdir(tmp_path, queue, name='job'):
    workdir = tmp_path / name
    workdir.mkdir(exist_ok=True)
    (workdir / 'train.hope').write_text(f'[resource]\nqueue = {queue}\n', encoding='utf-8')
    return str(workdir)


def _refusal(outcome):
    kind, text, fields = outcome
    assert kind == 'result' and fields['is_error'] is True
    document = json.loads(text)
    assert document == fields['structured_json']
    assert document['ok'] is False and document['submitted'] is False
    return document


def test_m17_submission_is_refused_before_the_call_on_rust(client):
    client.scene.write_policy(1, _policy(ENTRY))
    rs = client.call('submit_job', {'workdir': str(client.scene.tmp), 'usergroup': 'g', 'queue': M17})
    out = _refusal(rs)
    assert out['error_code'] == 'queue_off_limits' and out['stage'] == 'queue_policy'
    assert out['policy_entry']['id'] == 'm17' and out['policy_source'] == 'file'
    assert out['queue'] == M17 and 'm17' in out['error'] and out['policy_path'] in out['error']
    assert client.calls() == []


@pytest.mark.parametrize('variant', ['workdir', 'conf_name', 'arguments', 'extra', 'rerun', 'clone', 'codelab'])
def test_every_submission_shape_with_m17_is_refused(client, variant):
    tmp = client.scene.tmp
    client.scene.write_policy(1, _policy(ENTRY))
    banned, allowed = _workdir(tmp, M17, 'banned'), _workdir(tmp, H800, 'allowed')
    tool, arguments = {
        'workdir': ('submit_job', {'workdir': banned, 'usergroup': 'g'}),
        'conf_name': ('submit_job', {'workdir': banned, 'usergroup': 'g', 'conf_name': 'train.hope'}),
        'arguments': ('submit_job', {'workdir': allowed, 'usergroup': 'g', 'arguments': f'-Dafo.app.queue={M17} --foo'}),
        'extra': ('submit_job', {'workdir': allowed, 'usergroup': 'g', 'extra': {'queue': M17}}),
        'rerun': ('confirm_rerun', {'confirmation_token': 't', 'run_id': 'r', 'spec_job_id': 's',
                                    'job_name': 'j', 'hope_conf': f'queue = {M17}\n'}),
        'clone': ('catalog_write', {'operation': 'job_clone', 'path_params': {'jobId': '1'},
                                    'body': {'hopeConf': f'queue = {M17}\n'}, 'dry_run': False}),
        'codelab': ('catalog_write', {'operation': 'codelab_create', 'body': {'queue': M17}, 'dry_run': False}),
    }[variant]
    out = _refusal(client.call(tool, arguments))
    assert out['error_code'] == 'queue_off_limits'
    assert client.calls() == []


def test_allowed_queues_reach_the_server_unchanged_on_rust(client):
    client.scene.write_policy(1, _policy(ENTRY))
    allowed = _workdir(client.scene.tmp, H800)
    expected_calls = [
        ('submit_job', {'workdir': allowed, 'usergroup': 'g', 'queue': H800}),
        ('confirm_rerun', {'hope_conf': f'queue = {H800}\n'}),
        ('get_job', {'hope_run_id': 'x'}),
        ('catalog_write', {'operation': 'codelab_create', 'body': {'queue': H800}}),
        ('catalog_write', {'operation': 'codelab_create', 'body': {'name': 'box'}}),
    ]
    for tool, arguments in expected_calls:
        assert client.call(tool, arguments)[0] == 'result'
    recorded = client.calls()
    assert len(recorded) == 5
    assert [(row['name'], row['arguments']) for row in recorded] == expected_calls


def test_refusal_is_audited_with_queue_and_caller_on_rust(client):
    client.scene.write_policy(1, _policy(ENTRY))
    _refusal(client.call('submit_job', {'workdir': str(client.scene.tmp), 'usergroup': 'g', 'queue': M17},
                         meta={'tofu/project': '/projects/knowledge'}))
    rust = [fields for event, fields in client.host.audit if event == 'mcp_queue_policy_refusal']
    assert len(rust) == 1
    assert rust[0]['queue'] == M17 and rust[0]['owner_user_id'] == 1
    assert rust[0]['project'] == '/projects/knowledge' and rust[0]['tool'] == 'submit_job'


@pytest.mark.parametrize('policy_text', [None, '{broken', '{"version":1,"off_limits":[{"id":"x"}]}'])
def test_missing_or_invalid_policy_fails_closed_on_m17_on_rust(client, policy_text):
    client.scene.write_policy(1, policy_text)
    out = _refusal(client.call('submit_job', {'workdir': str(client.scene.tmp), 'usergroup': 'g', 'queue': M17}))
    assert out['error_code'] == 'queue_off_limits'
    assert out['policy_source'] == 'built-in default' and out['policy_entry']['id'] == 'm17'
    assert client.call('submit_job', {'workdir': str(client.scene.tmp), 'usergroup': 'g', 'queue': H800})[0] == 'result'
    assert len(client.calls()) == 1


def test_policy_file_is_the_single_source_on_rust(client):
    client.scene.write_policy(1, _policy({**ENTRY, 'id': 'td', 'queue': OTHER_BAN}))
    _refusal(client.call('submit_job', {'workdir': str(client.scene.tmp), 'usergroup': 'g', 'queue': OTHER_BAN}))
    assert client.call('submit_job', {'workdir': str(client.scene.tmp), 'usergroup': 'g', 'queue': M17})[0] == 'result'


def test_submission_with_no_resolvable_queue_is_unresolved_on_rust(client):
    client.scene.write_policy(1, _policy(ENTRY))
    empty = client.scene.tmp / 'empty'
    empty.mkdir()
    out = _refusal(client.call('submit_job', {'workdir': str(empty), 'usergroup': 'g'}))
    assert out['error_code'] == 'queue_policy_unresolved'
    assert client.calls() == []


def test_hope_mcp_under_another_name_is_guarded_and_other_servers_are_not(scene, rust_host):
    scene.write_policy(1, _policy(ENTRY))
    jobs = RustClient(scene, rust_host, server='jobs')
    try:
        _refusal(jobs.call('submit_job', {'workdir': str(scene.tmp), 'usergroup': 'g', 'queue': M17}))
        assert jobs.calls() == []
    finally:
        jobs.close()
    other = RustClient(scene, rust_host, server='other', launcher='other-mcp')
    try:
        assert other.call('submit_job', {'queue': M17})[0] == 'result'
        assert len(other.calls()) == 1
    finally:
        other.close()


# ── results, failures, deadlines, replay, cancellation ──────────────────────

@pytest.mark.parametrize('tool', ['get_job', 'structured', 'duplicate_json', 'media', 'tool_error',
                                  'large', 'catalog_write', 'sheet.get_range_data'])
def test_recorded_results_project_cleanly(client, tool):
    arguments = {'operation': 'noop'} if tool == 'catalog_write' else {}
    name = 'sheet_get_range_data' if tool == 'sheet.get_range_data' else tool
    kind, text, fields = client.call(name, arguments)
    assert kind == 'result'
    if tool == 'tool_error':
        assert fields['is_error'] is True and text.startswith('MCP Error: ')
    elif tool == 'large':
        assert '[Truncated:' in text and fields['document_text'] is not None
    elif tool == 'media':
        assert len(fields['image_contents']) >= 1
    elif tool in ('structured', 'duplicate_json'):
        assert fields['structured_json'] is not None


def test_peer_errors_keep_their_category(client):
    assert client.call('peer_error', {})[:2] == ('raised', 'error')


def test_coercion_and_trusted_meta_reach_the_server(client):
    rs = client.call('echo', {'n': ' 5 ', 'f': '2', 'flag': 'yes', 'tags': 'x', 'free': '1'},
                     meta={'tofu/project': '/canonical'})
    document = json.loads(rs[2]['structured_json'])
    assert document['arguments'] == {'n': 5, 'f': 2.0, 'flag': True, 'tags': ['x'], 'free': '1'}
    assert _application_meta(document['meta']) == {'tofu/project': '/canonical'}


def test_deadline_timeouts_then_degraded_fast_fail(client):
    for _ in range(3):
        assert client.call('hang', {}, timeout_override=1)[:2] == ('raised', 'timeout')
    rs = client.call('hang', {}, timeout_override=1)
    assert rs[0] == 'result'
    assert rs[1].startswith("MCP Error: server 'hope' is degraded — 3 consecutive call timeouts "
                            "(configured call budget: 1s)")


def test_dead_transport_replays_only_reads(client):
    rs = client.call('crash', {})
    assert rs[0] == 'result' and rs[1] == 'after restart'
    assert client.call('crash_write', {})[:2] == ('raised', 'transport')
    assert len(client.calls('crash_write')) == 1
    # The dead transport's catalog was refreshed; the server answers again.
    assert client.call('get_job', {})[0] == 'result'


def test_cancellation_stops_a_waiting_call_on_rust(client):
    cancel = threading.Event()
    threading.Timer(0.3, cancel.set).start()
    started = time.monotonic()
    with pytest.raises(CancelledError):
        client.rs.call_tool('mcp__hope__hang', {}, cancel=cancel)
    assert time.monotonic() - started < 30


def test_disabled_tools_are_refused_without_a_call(client):
    client.rs.set_disabled_tools('hope', ['get_job'])
    assert client.call('get_job', {}) == ('raised', 'invalid', 'ValueError')
    assert client.calls() == []


def test_catalog_rows_and_definitions_contract(client):
    rust_rows = client.rs.tool_index_rows()
    assert len(rust_rows) > 0
    names = [name for name, _, _ in rust_rows]
    assert 'mcp__hope__get_job' in names
    assert 'mcp__hope__sheet_get_range_data' in names
    for name, info, disabled in rust_rows:
        assert disabled is False
        assert info['server_name'] == 'hope'
        assert info['namespaced_name'] == name
        assert info['openai_def']['function']['name'] == name
    assert client.rs.get_openai_tool_defs() == [info['openai_def'] for _, info, _ in rust_rows]
    [rs_server] = client.rs.list_servers()
    assert rs_server['name'] == 'hope'
    assert rs_server['tools_count'] == len(rust_rows)
    assert len(rs_server['tool_names']) == len(rust_rows)


# ── the execution-host relay: a Python shard against the Rust owner ─────────

def test_python_relayed_bridge_reaches_the_rust_relay_owner(client):
    from lib.mcp.bridge_relay import RelayClient, RelayedMCPBridge, record_path
    project = client.scene.tmp / 'project'
    client.host.call('relay_start', {'project': str(project)}, timeout=30)
    try:
        shard = RelayedMCPBridge(RelayClient(record_path(project)), 1)
        assert shard.connected and shard.server_count == 1
        assert shard.get_tool_info('mcp__hope__get_job') == client.rs.get_tool_info('mcp__hope__get_job')
        direct = _outcome(lambda: client.rs.call_tool('mcp__hope__structured', {}))
        assert _outcome(lambda: shard.call_tool('mcp__hope__structured', {})) == direct
        assert _outcome(lambda: shard.call_tool('mcp__hope__peer_error', {}))[:2] == ('raised', 'error')
        client.scene.write_policy(1, _policy(ENTRY))
        refused = _outcome(lambda: shard.call_tool('mcp__hope__submit_job', {'workdir': '/x', 'queue': M17}))
        assert _refusal(refused)['error_code'] == 'queue_off_limits'
        cancel = threading.Event()
        threading.Timer(0.3, cancel.set).start()
        with pytest.raises(CancelledError):
            shard.call_tool('mcp__hope__hang', {}, cancel=cancel)
    finally:
        client.host.call('relay_stop', {}, timeout=30)
    assert not record_path(project).exists()


# ── pure owners: projection, environment, redaction, coercion, policy ───────

def _nested(depth):
    value = 1
    for _ in range(depth):
        value = [value]
    return value


_BIG = 'x' * 200_100
PROJECTIONS = [
    {'content': [{'type': 'text', 'text': 'plain'}]},
    {'content': [], 'structuredContent': {'b': [1, 2.0, 1e16, 1e-05], 'a': '三'}},
    {'content': [{'type': 'text', 'text': '{"a": 1}'}], 'structuredContent': {'a': 1}, 'isError': True},
    {'content': [{'type': 'text', 'text': 'x'}], 'structuredContent': {}},
    {'content': [{'type': 'text', 'text': _BIG}]},
    {'content': [{'type': 'text', 'text': 'y' * 300_000}]},
    {'content': [{'type': 'text', 'text': 'z'}], 'structuredContent': {'deep': _nested(33)}},
    {'content': [{'type': 'image', 'data': 'AAAA', 'mimeType': 'image/JPG', 'caption': 'c'}] * 22},
    {'content': [{'type': 'resource', 'resource': {'uri': 'u://1', 'text': 't'}}, {'type': 'mystery'}]},
    {'content': [{'type': 'text', 'text': str(i)} for i in range(1030)]},
]


@pytest.mark.parametrize('index', range(len(PROJECTIONS)))
def test_result_projection_contract(rust_host, index):
    from lib.mcp.result_content import MAX_MCP_CONTENT_BLOCKS, MAX_MCP_IMAGES_PER_TURN
    raw = PROJECTIONS[index]
    rust = rust_host.call('project_result', {'result': raw}, timeout=60)
    text, fields = rust['text'], rust['tool_result']
    if index == 0:
        assert text == 'plain' and fields['document_text'] == 'plain'
        assert fields['structured_json'] is None and fields['is_error'] is False
    elif index == 1:
        assert fields['structured_json'] is not None
        assert json.loads(fields['structured_json']) == raw['structuredContent']
        assert text == fields['structured_json']
    elif index == 2:
        assert fields['is_error'] is True and text == 'MCP Error: {"a": 1}'
        assert fields['structured_json'] == '{"a": 1}'
    elif index == 3:
        assert text == 'x\n\n[Structured result]\n{}' and fields['structured_json'] == '{}'
    elif index == 4:
        assert '[Truncated:' in text and fields['document_text'] == _BIG
    elif index == 5:
        assert '[Truncated:' in text and fields['document_text'] == 'y' * 300_000
    elif index == 6:
        assert fields['structured_json'] is None and 'Structured result omitted' in text
        assert fields['document_error'] is not None
    elif index == 7:
        assert len(fields['image_contents']) == MAX_MCP_IMAGES_PER_TURN + 1
        assert fields['image_contents'][0]['mimeType'] == 'image/jpeg'
        assert fields['image_contents'][-1]['reason'] == 'image_count_limit'
    elif index == 8:
        assert 't' in text and '[mystery content]' in text
    elif index == 9:
        assert fields['retention_error'] == 'content_block_limit'
        assert len(fields['content_blocks']) == MAX_MCP_CONTENT_BLOCKS + 1


def test_stdio_environment_matches_python(rust_host, scene, monkeypatch):
    import lib.proxy
    from lib.mcp.stdio_environment import build_stdio_environment
    monkeypatch.setattr(lib.proxy, 'first_reachable_global_proxy_url', lambda: None, raising=False)
    monkeypatch.setenv('GITHUB_TOKEN', 'ambient-secret')
    monkeypatch.setenv('TOFU_STORAGE_TOKEN', 'live-storage')
    monkeypatch.setenv('TOFU_HTTPS_PROXY', 'http://proxy.invalid:3128')
    monkeypatch.delenv('HTTPS_PROXY', raising=False)
    monkeypatch.delenv('https_proxy', raising=False)
    cases = [
        ({'command': 'x', 'env': {'A': '1', 'PATH': '/only/here'}}, 1),
        ({'command': 'x', 'env': {'TOFU_DATA_DIR': '/explicit'}}, None),
        ({'command': 'x', 'env': {'XDG_DATA_HOME': '/mine', 'UV_PYTHON': '3.11'}}, 7),
        ({'command': 'x'}, 3),
    ]
    for config, owner in cases:
        python = build_stdio_environment(json.loads(json.dumps(config)), owner_user_id=owner)
        rust = rust_host.call('stdio_environment', {
            **scene.host_settings(), 'config': config, 'owner_user_id': owner,
            'process_env': dict(os.environ)}, timeout=30)
        assert rust == python, config
        assert 'GITHUB_TOKEN' not in rust and 'TOFU_STORAGE_TOKEN' not in rust
    from lib.mcp.rust_host import RustHostError
    for config, owner in [({'env': {'TOFU_MCP_OWNER_ID': 'tofu:9'}}, None), ({'env': {'K': 'vault:missing_entry'}}, 1),
                          ({'env': 'oops'}, None)]:
        with pytest.raises(ValueError) as python_error:
            build_stdio_environment(config, owner_user_id=owner)
        with pytest.raises(RustHostError) as rust_error:
            rust_host.call('stdio_environment', {**scene.host_settings(), 'config': config, 'owner_user_id': owner,
                                                 'process_env': dict(os.environ)}, timeout=30)
        if 'vault' not in json.dumps(config):
            assert str(rust_error.value) == str(python_error.value)
        else:
            assert 'missing_entry' in str(rust_error.value) and 'not configured' in str(rust_error.value)


def test_redaction_matches_python(rust_host):
    from lib.mcp.transport import header_env_keys, redact_config, scrub_text
    configs = [
        {'command': 'npx', 'args': ['-y', 'x'], 'env': {'KEY': 's3cret'}, 'timeout': 30, 'surprise': {'a': 1}},
        {'transport': 'http', 'url': 'https://mcp.amap.com/mcp?key=${AMAP}&v=2&flag', 'headers': {
            'Authorization': 'Bearer ${TOKEN}', 'X-Static': 'literal-secret-value', 'X-Short': 'a b'}},
        {'url': 'https://h/p?', 'headers': {}},
    ]
    for config in configs:
        result = rust_host.call('redact_config', {'config': config}, timeout=30)
        assert result['config'] == redact_config(config)
        assert rust_host.call('header_env_keys', {'config': config}, timeout=30) == header_env_keys(config)
    for text in ["httpx error for url 'https://mcp.amap.com/mcp?key=REAL&x=${Y}' (401)",
                 'see http://a/b?c=d and https://e/f', 'no url here', '']:
        assert rust_host.call('scrub_text', {'text': text}, timeout=30) == scrub_text(text)


def test_coercion_contract(rust_host):
    schema = {'properties': {
        'i': {'type': 'integer'}, 'n': {'type': ['number', 'null']}, 'b': {'type': 'boolean'},
        'a': {'type': 'array', 'items': {'type': 'integer'}}, 'ao': {'type': 'array'},
        'u': {'anyOf': [{'type': 'integer'}, {'type': 'boolean'}]},
        'o': {'type': 'object', 'properties': {'k': {'type': 'integer'}}},
        's': {'type': 'string'}}}
    cases = [
        (
            {'i': '12', 'n': '1.5', 'b': 'no', 'a': ['1', 'x'], 'ao': 'one', 'u': 'true',
             'o': {'k': '3', 'z': '4'}, 's': 5},
            {'i': 12, 'n': 1.5, 'b': False, 'a': [1, 'x'], 'ao': ['one'], 'u': True,
             'o': {'k': 3, 'z': '4'}, 's': 5},
        ),
        (
            {'i': '-3', 'n': 'abc', 'b': 'maybe', 'a': '7', 'u': '9', 'o': 'flat'},
            {'i': -3, 'n': 'abc', 'b': 'maybe', 'a': [7], 'u': 9, 'o': 'flat'},
        ),
        (
            {'i': '1.0', 'n': '  2 ', 'extra': [1]},
            {'i': '1.0', 'n': 2.0, 'extra': [1]},
        ),
    ]
    for arguments, expected in cases:
        assert rust_host.call('coerce', {'arguments': arguments, 'schema': schema}, timeout=30) == expected


INVALID_POLICIES = [
    '[]', '{"version": 2, "off_limits": []}', '{"version": true, "off_limits": []}',
    '{"version": 1, "off_limits": {}}', '{"version": 1, "off_limits": [{"id": "a", "queue": "q", "since": "s"}]}',
    '{"version": 1, "off_limits": [{"id": "-bad", "queue": "q", "since": "s", "reason": "r"}]}',
    '{"version": 1, "off_limits": [{"id": "a", "queue": "q", "since": "s", "reason": "r"},'
    ' {"id": "a", "queue": "q", "since": "s", "reason": "r"}]}',
    '{"version": 1, "off_limits": [{"id": "a", "queue": "q", "since": " ", "reason": "r"}]}',
    '{"version": 1, "off_limits": [{"id": "a", "queue": "q", "since": "s", "reason": "r", "projects": ["rel"]}]}',
    '{"version": 1, "off_limits": [{"id": "a", "queue": "q", "since": "s", "reason": "r", "x": 1}]}',
    '{"version": 1, "version": 1, "off_limits": []}',
    '{"version": 1, "off_limits": [{"id": "a", "queue": "q", "since": "s", "reason": "r", "projects": ["/p"]}]}',
]


@pytest.mark.parametrize('text', INVALID_POLICIES)
def test_policy_validation_matches_the_python_loader(rust_host, tmp_path, text):
    from lib.tools.hope_queue_policy import load_policy
    path = tmp_path / 'HOPE_QUEUE_POLICY.json'
    path.write_text(text, encoding='utf-8')
    python = load_policy(str(path))
    rust = rust_host.call('load_policy', {'path': str(path)}, timeout=30)
    assert rust['default_reason'] == python.default_reason
    assert rust['entries'] == [dict(entry) for entry in python.entries]
    assert rust['described'] == python.described


def test_policy_file_kinds_match_the_python_loader(rust_host, tmp_path):
    from lib.tools.hope_queue_policy import load_policy
    link = tmp_path / 'link.json'
    link.symlink_to(tmp_path / 'target.json')
    (tmp_path / 'target.json').write_text('{"version": 1, "off_limits": []}', encoding='utf-8')
    big = tmp_path / 'big.json'
    big.write_text(' ' * 70000, encoding='utf-8')
    for path in ['', str(tmp_path / 'absent.json'), str(link), str(tmp_path), str(big), '/dev/null']:
        rust = rust_host.call('load_policy', {'path': path}, timeout=30)
        assert rust['default_reason'] == load_policy(path).default_reason, path


def test_cli_submission_parsing_matches_python(rust_host, tmp_path):
    from lib.tools.hope_queue_policy import submission_request
    (tmp_path / 'a.hope').write_text('queue = root.a\n', encoding='utf-8')
    (tmp_path / 'b.hope').write_text('afo.app.queue: "root.b"\n', encoding='utf-8')
    xml = tmp_path / 'conf.xml'
    xml.write_text('<configuration><property><name>queue</name><value>root.x</value></property>'
                   '</configuration>', encoding='utf-8')
    for argv in [
        ['hope', 'run'], ['hope', 'run', 'a.hope', '-Dqueue=root.d'], ['hope', 'quickrun', '--queue', 'root.q'],
        ['hope', 'workbench', '--init', '--xml', str(xml)], ['hope', 'list'], ['mlp', 'hope', 'run', '--queue=root.z'],
        ['mlp', 'job', 'rerun', '--hope-conf', 'queue = root.r'], ['mlp', 'job', 'clone', '--hope-conf', 'a.hope'],
        ['mlp', 'job', 'clone'], ['other'],
    ]:
        python = submission_request(argv, str(tmp_path))
        rust = rust_host.call('cli_submission_request', {'argv': argv, 'cwd': str(tmp_path)}, timeout=30)
        assert (None if rust is None else (rust[0], rust[1])) == python, argv


def test_namespaced_names_and_schema_hashes(rust_host):
    from lib.mcp.types import namespaced_tool_names
    raw = ['a.b', 'a_b', 'hope_login', 'x' * 90, 'ok']
    assert rust_host.call('namespaced_names', {'server': 'hope', 'tools': raw}, timeout=30) == \
        namespaced_tool_names('hope', raw)
    tool = {'name': 't', 'description': 'd', 'inputSchema': {'type': 'object'},
            'annotations': {'readOnlyHint': True, 'title': 'T'}}
    canonical = json.dumps({
        'name': 't', 'description': 'd', 'inputSchema': {'type': 'object'},
        'annotations': {'title': 'T', 'readOnlyHint': True, 'destructiveHint': None,
                        'idempotentHint': None, 'openWorldHint': None},
    }, sort_keys=True, separators=(',', ':'))
    expected = 'sha256:' + hashlib.sha256(canonical.encode('utf-8')).hexdigest()
    assert rust_host.call('schema_hash', {'tool': tool}, timeout=30) == expected
    # Explicit _meta.schemaHash overrides computed digest.
    override = {**tool, '_meta': {'schemaHash': 'server-supplied-v2'}}
    assert rust_host.call('schema_hash', {'tool': override}, timeout=30) == 'server-supplied-v2'


# ── trusted request meta (retired test_hope_queue_policy_bridge.py) ──────────

def test_meta_reaches_the_server_without_changing_arguments_on_rust(client):
    rs = client.call('echo', {'workdir': '/tmp'}, meta={'tofu/project': '/canonical'})
    received = json.loads(rs[2]['structured_json'])
    assert received['arguments'] == {'workdir': '/tmp'}
    assert _application_meta(received['meta']) == {'tofu/project': '/canonical'}
    assert client.calls('echo')[0]['name'] == 'echo'


# ── the execution-plane relay (test_mcp_bridge_relay.py, Rust owner) ────────

CHAOS = ROOT / 'tests' / 'chaos' / 'mcp_server.py'
# A test bound for one wait on a real process, not a product timer.
DEADLINE_S = 60.0


def _chaos_row(state, command=sys.executable):
    state.mkdir(parents=True, exist_ok=True)
    (state / 'schema').write_text('v1')
    return {'transport': 'stdio', 'command': command, 'args': [str(CHAOS), str(state)], 'enabled': True}


def _chaos_log(state, name='calls.log'):
    path = state / name
    return path.read_text().splitlines() if path.exists() else []


def _wait(predicate, what):
    deadline = time.monotonic() + DEADLINE_S
    while not predicate():
        assert time.monotonic() < deadline, what
        time.sleep(0.05)


def _relay_environment():
    env = {k: v for k, v in os.environ.items() if k not in ('TOFU_PROCESS_ROLE', 'npm_config_cache')}
    env['PYTHONPATH'] = str(ROOT)
    return env


class RustOwner:
    """One Rust execution host: its bridge, its chaos servers ``hope``/``github`` and its published relay."""

    def __init__(self, tmp_path, host):
        from lib.mcp.rust_host import RustMCPBridge
        self.project = tmp_path / 'rust-project'
        self.states = {name: tmp_path / 'rust' / name for name in ('hope', 'github')}
        self.host = host
        self.bridge = RustMCPBridge(host, 1)
        for name, state in self.states.items():
            self.bridge.connect_server(name, _chaos_row(state))
        host.call('relay_start', {'project': str(self.project)}, timeout=30)

    def shard(self):
        from lib.mcp import bridge_relay
        return bridge_relay.RelayedMCPBridge(bridge_relay.RelayClient(bridge_relay.record_path(self.project)), 1)

    def active_calls(self):
        return self.host.call('relay_active_calls', {}, timeout=30)

    def close(self):
        self.host.call('relay_stop', {}, timeout=30)
        self.bridge.disconnect_all()


@pytest.fixture
def owner(tmp_path, scene, rust_host):
    made = RustOwner(tmp_path, rust_host)
    yield made
    made.close()


def test_a_shard_sees_exactly_the_owners_catalog_and_grants_on_rust(owner):
    shard = owner.shard()
    assert shard.connected and shard.server_count == 2
    assert shard.get_openai_tool_defs() == owner.bridge.get_openai_tool_defs()
    assert shard.get_tool_catalog_snapshot() == owner.bridge.get_tool_catalog_snapshot()
    assert sorted(row['name'] for row in shard.list_servers()) == ['github', 'hope']
    generation = shard.tool_catalog_generation()
    assert shard.tool_catalog_generation() == generation

    owner.bridge.set_disabled_tools('hope', ['chaos_record'])
    assert shard.tool_catalog_generation() != generation
    assert 'mcp__hope__chaos_record' not in shard.get_tool_safety()
    assert ('mcp__hope__chaos_record', True) in [(ns, disabled) for ns, _i, disabled in shard.tool_index_rows()]
    with pytest.raises(ValueError, match='disabled by user'):
        shard.call_tool('mcp__hope__chaos_record', {'note': 'forbidden'})
    assert shard.get_openai_tool_defs() == owner.bridge.get_openai_tool_defs()


def test_get_bridge_in_a_shard_relays_to_rust_owner(owner):
    from lib.mcp import bridge_relay, get_bridge
    try:
        assert bridge_relay.configure_mcp_owner(
            process_role='execution_shard', environ={'TOFU_PROJECT_PATH': str(owner.project)}) == 'relay'
        relayed = get_bridge(1)
        assert isinstance(relayed, bridge_relay.RelayedMCPBridge)
        assert relayed.is_mcp_tool('mcp__github__chaos_record')
        with pytest.raises(RuntimeError, match='owned by the execution host'):
            relayed.connect_server('other', {})
    finally:
        bridge_relay.stop_mcp_owner()
    assert bridge_relay.relayed_bridge(1) is None


def test_a_relayed_call_runs_once_and_keeps_its_result_and_failure_kind_on_rust(owner):
    shard = owner.shard()
    recorded = _outcome(lambda: shard.call_tool('mcp__hope__chaos_record', {'note': 'one'}))
    assert recorded[1] == 'recorded one'
    assert _chaos_log(owner.states['hope']).count('record one') == 1
    missing = _outcome(lambda: shard.call_tool('mcp__nowhere__tool', {}))
    assert missing[:2] == ('raised', 'invalid')
    cancelled = threading.Event()
    cancelled.set()
    with pytest.raises(CancelledError):
        shard.call_tool('mcp__hope__chaos_record', {'note': 'never'}, cancel=cancelled)
    assert 'record never' not in _chaos_log(owner.states['hope'])


def test_a_server_killed_mid_call_is_a_transport_failure_never_replayed_on_rust(owner):
    from lib.mcp.client._errors import _is_transport_dead_error
    shard = owner.shard()
    with pytest.raises(Exception) as failure:
        shard.call_tool('mcp__github__chaos_crash', {})
    assert _is_transport_dead_error(failure.value), repr(failure.value)
    assert _chaos_log(owner.states['github']).count('crash') == 1, 'a crashing call was replayed'
    assert shard.call_tool('mcp__github__chaos_record', {'note': 'after'}) == 'recorded after'
    assert len(_chaos_log(owner.states['github'], 'launches.log')) == 2


_SHARD_CALL = """
import json, sys
from lib.mcp import bridge_relay
from lib.mcp.client import get_bridge
bridge_relay.configure_mcp_owner(process_role='execution_shard', environ={'TOFU_PROJECT_PATH': sys.argv[1]})
print(json.dumps(str(get_bridge(1).call_tool(sys.argv[2], json.loads(sys.argv[3])))), flush=True)
"""


def test_a_shard_killed_mid_call_withdraws_the_owners_call_on_rust(owner):
    hold = owner.states['hope'] / 'hold-call'
    hold.touch()
    shard = subprocess.Popen(
        [sys.executable, '-c', _SHARD_CALL, str(owner.project), 'mcp__hope__chaos_wait', '{"note": "k"}'],
        env=_relay_environment(), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    try:
        _wait(lambda: 'wait k' in _chaos_log(owner.states['hope']), 'the shard call never arrived')
        assert owner.active_calls() == 1
        shard.kill()
        shard.wait()
        _wait(lambda: owner.active_calls() == 0, "the owner kept the dead shard's call")
    finally:
        hold.unlink(missing_ok=True)
        if shard.poll() is None:
            shard.kill()
            shard.wait()
    assert _chaos_log(owner.states['hope']).count('wait k') == 1, 'the call was replayed'


class _OwnerProcess:
    """A Rust ``tofu-mcp-host`` execution owner that can be SIGKILLed."""

    def __init__(self, project, rows, binary, settings):
        from lib.mcp.rust_host import RustMCPBridge, RustMCPHost
        self.host = RustMCPHost(binary, env=dict(os.environ))
        self.host.call('configure', settings, timeout=30)
        bridge = RustMCPBridge(self.host, 1)
        for name, row in rows.items():
            bridge.connect_server(name, row)
        self.host.call('relay_start', {'project': str(project)}, timeout=30)
        self.process = self.host._proc

    def kill(self):
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.process.wait()
        self.host.close()


def test_execution_host_restart_with_shards_alive_on_rust(tmp_path, scene, mcp_host_binary):
    from lib.mcp import bridge_relay
    state = tmp_path / 'hope'
    rows = {'hope': _chaos_row(state)}
    project = tmp_path / 'project'
    start = lambda: _OwnerProcess(project, rows, mcp_host_binary, scene.host_settings())  # noqa: E731
    owner_proc = start()
    shard = bridge_relay.RelayedMCPBridge(bridge_relay.RelayClient(bridge_relay.record_path(project)), 1)
    try:
        assert shard.call_tool('mcp__hope__chaos_record', {'note': 'before'}) == 'recorded before'
        before = shard.tool_catalog_generation()
        (state / 'hold-call').touch()
        result = {}

        def in_flight():
            try:
                result['result'] = shard.call_tool('mcp__hope__chaos_wait', {'note': 'lost'})
            except Exception as exc:  # noqa: BLE001 - the failure is the assertion
                result['error'] = exc

        caller = threading.Thread(target=in_flight)
        caller.start()
        _wait(lambda: 'wait lost' in _chaos_log(state), 'the in-flight call never reached the server')
        owner_proc.kill()
        caller.join(DEADLINE_S)
        assert isinstance(result.get('error'), ConnectionError), result
        assert 'outcome is unknown' in str(result['error'])
        assert not shard.connected and shard.get_openai_tool_defs() == []
        (state / 'hold-call').unlink()

        owner_proc = start()
        assert shard.connected
        assert shard.tool_catalog_generation() != before
        assert shard.call_tool('mcp__hope__chaos_record', {'note': 'after'}) == 'recorded after'
    finally:
        (state / 'hold-call').unlink(missing_ok=True)
        owner_proc.kill()
    calls = _chaos_log(state)
    assert calls.count('wait lost') == 1, 'the lost call was replayed'
    assert calls.count('record before') == 1 and calls.count('record after') == 1


_SHARD_SESSIONS = """
import json, sys, threading
from lib.mcp import bridge_relay
from lib.mcp.client import get_bridge
bridge_relay.configure_mcp_owner(process_role='execution_shard', environ={'TOFU_PROJECT_PATH': sys.argv[1]})
shard, sessions = sys.argv[2], int(sys.argv[3])
results, servers = {}, set()

def session(index):
    bridge = get_bridge(1)
    servers.update(row['server_name'] for row in bridge.get_tool_catalog_snapshot())
    for server in ('hope', 'github'):
        note = f'{shard}-{index}-{server}'
        results[note] = str(bridge.call_tool(f'mcp__{server}__chaos_record', {'note': note}))

threads = [threading.Thread(target=session, args=(index,)) for index in range(sessions)]
for thread in threads: thread.start()
for thread in threads: thread.join()
print(json.dumps({'results': results, 'servers': sorted(servers)}), flush=True)
"""


def test_twenty_sessions_across_shards_reach_one_server_set_on_rust(owner):
    shards = [subprocess.Popen([sys.executable, '-c', _SHARD_SESSIONS, str(owner.project), f's{index}', '5'],
                               env=_relay_environment(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
              for index in range(4)]
    notes = {}
    for process in shards:
        out, err = process.communicate(timeout=DEADLINE_S)
        assert process.returncode == 0, err.decode()[-2000:]
        report = json.loads(out.decode().strip().splitlines()[-1])
        assert report['servers'] == ['github', 'hope'], 'a shard is missing a server'
        notes.update(report['results'])
    assert len(notes) == 40
    assert all(result == f'recorded {note}' for note, result in notes.items())
    for name, state in owner.states.items():
        expected = sorted(f'record {note}' for note in notes if note.endswith(name))
        assert sorted(line for line in _chaos_log(state) if line.startswith('record ')) == expected, \
            'a call was lost or ran twice'
        assert len(_chaos_log(state, 'launches.log')) == 1, 'a shard launched its own server'


_TRY_LOCK = """
import fcntl, os, sys
fd = os.open(sys.argv[1], os.O_RDWR | os.O_CREAT, 0o600)
try:
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    print('held')
else:
    print('free')
"""


@pytest.mark.parametrize('launcher, held', [('npx', True), ('python', False)])
def test_an_npm_cache_launcher_holds_the_cache_until_its_handshake_on_rust(
        tmp_path, scene, monkeypatch, mcp_host_binary, launcher, held):
    from lib.mcp.rust_host import RustMCPBridge, RustMCPHost
    # Derives the cache from TOFU_MCP_CACHE_DIR, never an inherited npm_config_cache.
    monkeypatch.delenv('npm_config_cache', raising=False)
    host = RustMCPHost(mcp_host_binary, env=dict(os.environ))
    host.call('configure', scene.host_settings(), timeout=30)
    lock = scene.cache / 'npm' / '.tofu-launch.lock'
    state_of = lambda: subprocess.run([sys.executable, '-c', _TRY_LOCK, str(lock)], capture_output=True,  # noqa: E731
                                      text=True, check=True).stdout.strip()
    command = sys.executable
    if launcher == 'npx':
        command = str(tmp_path / 'bin' / 'npx')
        Path(command).parent.mkdir()
        Path(command).write_text(f'#!/bin/sh\nexec {sys.executable} "$@"\n')
        os.chmod(command, 0o755)
    bridge = RustMCPBridge(host, 1)
    state = tmp_path / 'rust-server'
    row = _chaos_row(state, command)
    (state / 'hold-initialize').touch()
    connect = threading.Thread(target=bridge.connect_server, args=('srv', row))
    connect.start()
    try:
        _wait(lambda: _chaos_log(state, 'launches.log'), 'the server never launched')
        assert state_of() == ('held' if held else 'free')
        (state / 'hold-initialize').unlink()
        connect.join(DEADLINE_S)
        assert bridge.is_mcp_tool('mcp__srv__chaos_record')
        assert state_of() == 'free'
    finally:
        (state / 'hold-initialize').unlink(missing_ok=True)
        connect.join(DEADLINE_S)
        bridge.disconnect_all()
        host.close()
