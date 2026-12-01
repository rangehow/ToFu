"""The Rust MCP client's lifecycle (packages/tofu-mcp/src/bridge/lifecycle.rs) contract tests.

Every case drives ``RustMCPBridge`` / ``tofu-mcp-host`` against the recorded
replay server (tests/fixtures/mcp_sessions/lifecycle_like.json) and raw stdio
peers. Covered: the keepalive/liveness sweep (an uncached ``tools/list`` probe,
no ping, no reconnect storm; a dead child reconnected), reconnects and the
circuit breaker, first-connect recovery through ``connect_all``, idle parking
that kills the child and wakes on the next call, ``tools/list_changed``, the
protocol compatibility notice and the 2026-07-28 negotiation, reconnects
re-reading the catalog into a task's live schemas, failure classification by
JSON-RPC code, the degraded fast-fail and replay rules over recorded codes,
and shutdown disposal.

Time-driven cases use the host's deterministic seams (``sweep_once``,
``advance_clock``).
"""
from __future__ import annotations

import json
import os
import signal
import sys
import textwrap
import time
from pathlib import Path

import pytest

from lib.mcp.types import MCP_STDIO_IDLE_SECONDS
from tests.mcp_protocol.rust_parity_support import (  # noqa: F401 - fixtures
    SESSIONS, mcp_host_binary, rust_host, scene,
)
__all__ = ['mcp_host_binary', 'rust_host', 'scene']

pytestmark = pytest.mark.unit

LIFE = 'lifecycle_like.json'

COVERS: dict[str, list[str]] = {
    'test_mcp_recovery_classification.py': [
        'test_failure_codes_classify_identically',
        'test_malformed_codes_are_no_protocol_reply',
        'test_recorded_timeout_codes_drive_the_degraded_gate',
        'test_answered_parameter_errors_neither_reconnect_nor_block_correction',
        'test_peer_answer_breaks_a_timeout_streak',
    ],
    'test_mcp_error_classify_rename_safe.py': [
        'test_failure_codes_classify_identically',
        'test_recorded_timeout_codes_drive_the_degraded_gate',
    ],
    'test_mcp_startup_lifecycle.py': [
        'test_shutdown_disposes_every_child_and_admits_no_call',
        'cargo:tests/lifecycle.rs::connection_cannot_publish_after_shutdown',
        'cargo:tests/lifecycle.rs::maintenance_task_ends_when_stopped',
    ],
}

RETIRED_COVERS: dict[str, list[str]] = {
    'test_mcp_liveness_probe.py': [
        'test_failure_codes_classify_identically',
        'test_liveness_sweep_probes_with_uncached_tools_list_and_never_reconnects',
        'test_a_killed_child_is_reconnected_by_the_sweep',
        'cargo:tests/lifecycle.rs::liveness_ping_method_not_found_never_reconnects',
        'cargo:tests/lifecycle.rs::liveness_falls_back_to_a_probe_the_peer_implements',
        'cargo:tests/lifecycle.rs::liveness_memo_stops_repaying_the_fallback_walk',
        'cargo:tests/lifecycle.rs::liveness_prefers_server_discover',
        'cargo:tests/lifecycle.rs::liveness_modern_session_never_pings',
        'cargo:tests/lifecycle.rs::liveness_sdk_v2_client_never_pings_a_legacy_peer',
        'cargo:tests/lifecycle.rs::liveness_skips_a_probe_that_needs_arguments',
        'cargo:tests/lifecycle.rs::liveness_healthy_ping_short_circuits',
        'cargo:tests/lifecycle.rs::liveness_other_protocol_error_is_alive_without_moving_on',
        'cargo:tests/lifecycle.rs::liveness_dead_pipe_triggers_reconnect',
        'cargo:tests/lifecycle.rs::liveness_peer_that_never_answers_triggers_reconnect',
        'cargo:tests/lifecycle.rs::liveness_credential_probe_runs_when_ping_answers_method_not_found',
        'cargo:tests/lifecycle.rs::liveness_credential_probe_skipped_on_a_dead_transport',
        'cargo:tests/lifecycle.rs::liveness_no_usable_probe_reads_alive',
    ],
    'test_mcp_idle_parking.py': [
        'test_idle_stdio_server_exits_and_transparently_restarts',
        'test_idle_parking_skips_young_servers',
        'test_maintenance_parks_before_liveness_work',
        'cargo:tests/lifecycle.rs::idle_parking_releases_transport_but_preserves_catalog',
        'cargo:tests/lifecycle.rs::idle_parking_skips_active_young_and_remote_servers',
        'cargo:tests/lifecycle.rs::idle_parked_catalog_wakes_on_the_next_call',
        'cargo:tests/lifecycle.rs::idle_call_activity_is_released_on_failure',
        'cargo:tests/lifecycle.rs::idle_maintenance_parks_before_liveness_work',
        'cargo:tests/lifecycle.rs::sweep_reconnects_inline_on_the_current_thread_runtime',
        'cargo:tests/lifecycle.rs::credential_probe_is_singleflight_per_server_and_unbounded_across_servers',
    ],
    'test_mcp_v2_protocol.py': [
        'test_protocol_negotiation_and_compatibility_notice',
        'test_idle_stdio_server_exits_and_transparently_restarts',
    ],
    'test_mcp_handshake_deadline_scope.py': [
        'test_explicit_per_server_budget_still_bounds_the_call',
        'test_unbudgeted_call_waits_past_the_handshake_phase',
        'cargo:tests/lifecycle.rs::unbudgeted_call_outlives_the_handshake_budget',
        'cargo:tests/lifecycle.rs::explicit_per_server_budget_still_bounds_the_call',
    ],
    'test_mcp_initial_connect_recovery.py': [
        'test_a_failed_first_connect_is_retried_by_the_keepalive',
        'test_a_server_disabled_since_boot_is_forgotten',
        'cargo:tests/lifecycle.rs::failed_first_connect_is_retried_by_the_keepalive',
        'cargo:tests/lifecycle.rs::retry_connects_with_the_stored_row_and_resets_the_breaker',
        'cargo:tests/lifecycle.rs::server_disabled_since_boot_is_forgotten_not_retried',
        'cargo:tests/lifecycle.rs::forget_disconnect_clears_a_first_connect_backoff',
        'cargo:tests/lifecycle.rs::failed_runtime_connect_handed_to_the_keepalive_is_retried',
    ],
    'test_mcp_reconnect_rereads_catalog.py': [
        'test_every_reconnect_rereads_tool_definitions',
        'cargo:tests/lifecycle.rs::reconnect_rereads_tool_definitions',
        'cargo:tests/lifecycle.rs::crashed_server_recovered_by_the_next_call_rereads_tool_definitions',
        'cargo:tests/lifecycle.rs::explicit_connect_of_a_connected_server_rereads_tool_definitions',
    ],
    'test_mcp_live_schema_refresh.py': [
        'test_task_calls_after_a_server_upgrade_use_the_live_schema',
        'test_list_changed_rebuilds_the_catalog_without_reconnect',
        'test_list_changed_on_a_2026_07_28_session_refreshes_catalog',
        'cargo:tests/lifecycle.rs::list_changed_replaces_the_catalog_and_bumps_the_generation',
        'cargo:tests/lifecycle.rs::list_changed_from_a_replaced_session_is_ignored',
    ],
    'test_mcp_loop_shutdown.py': [
        'test_shutdown_disposes_every_child_and_admits_no_call',
        'cargo:tests/lifecycle.rs::disconnect_all_closes_every_transport_before_returning',
        'cargo:tests/lifecycle.rs::connection_cannot_publish_after_shutdown',
        'cargo:tests/lifecycle.rs::calls_after_shutdown_are_refused_without_a_send',
        'cargo:tests/lifecycle.rs::maintenance_task_ends_when_stopped',
    ],
    'test_mcp_submission_lifecycle.py': [
        'cargo:tests/lifecycle.rs::a_stuck_close_is_bounded_by_the_disconnect_budget',
        'cargo:tests/lifecycle.rs::maintenance_task_ends_when_stopped',
        'cargo:tests/lifecycle.rs::connection_cannot_publish_after_shutdown',
    ],
    'test_mcp_disconnect_recovery.py': [
        'test_dead_transport_replay_follows_the_read_declaration',
        'test_a_dead_transport_refreshes_the_catalog_without_replaying_the_call',
        'test_replay_override_must_be_a_host_boolean',
        'cargo:tests/call_path.rs::reconnect_rechecks_the_original_read_declaration_before_replay',
        'cargo:tests/call_path.rs::owner_cancellation_during_reconnect_prevents_replay',
        'cargo:tests/call_path.rs::retried_read_settles_health_once_without_a_third_execution',
        'cargo:tests/call_path.rs::failed_refresh_keeps_the_original_transport_failure',
    ],
    'test_mcp_call_health.py': [
        'test_recorded_timeout_codes_drive_the_degraded_gate',
        'test_a_declared_wait_extends_the_configured_budget',
        'test_tool_level_errors_never_count_as_timeouts',
        'test_explicit_per_server_budget_still_bounds_the_call',
    ],
}


# ── raw stdio peer fixtures ──────────────────────────────────────────────────

_DOCS_SERVER = textwrap.dedent(
    r'''
    import json
    import sys

    with open(sys.argv[1], encoding='utf-8') as version_file:
        version = version_file.read().strip()
    doc_properties = {'doc': {'type': 'string'}}
    if version == 'old':
        doc_properties['max_rows'] = {
            'type': 'integer', 'minimum': 1, 'maximum': 5000, 'default': 2000}
    tools = [
        {'name': 'read_doc', 'description': 'Read a document (' + version + ').',
         'inputSchema': {'type': 'object', 'properties': doc_properties,
                         'required': ['doc'], 'additionalProperties': False}},
        {'name': 'ping', 'description': 'Liveness.',
         'inputSchema': {'type': 'object', 'properties': {}}},
    ]

    def send(request_id, *, result=None, error=None):
        message = {'jsonrpc': '2.0', 'id': request_id}
        if error is not None:
            message['error'] = error
        else:
            message['result'] = result
        sys.stdout.write(json.dumps(message) + '\n')
        sys.stdout.flush()

    def text(value, is_error=False):
        return {'content': [{'type': 'text', 'text': value}], 'isError': is_error}

    for line in sys.stdin:
        request = json.loads(line)
        method = request.get('method', '')
        request_id = request.get('id')
        if request_id is None:
            continue
        if method == 'initialize':
            send(request_id, result={
                'protocolVersion': '2025-11-25', 'capabilities': {'tools': {}},
                'serverInfo': {'name': 'fake-docs', 'version': version}})
        elif method == 'tools/list':
            send(request_id, result={'tools': tools})
        elif method == 'tools/call':
            params = request.get('params') or {}
            arguments = params.get('arguments') or {}
            if params.get('name') == 'read_doc':
                extra = sorted(set(arguments) - set(doc_properties))
                if extra:
                    send(request_id, result=text(json.dumps({
                        'ok': False, 'error_code': 'BAD_ARGUMENTS',
                        'error': 'arguments contains an unadvertised property',
                        'extra': extra}), True))
                else:
                    send(request_id, result=text('doc ' + arguments['doc'] + ' @' + version))
            else:
                send(request_id, result=text('pong @' + version))
        else:
            send(request_id, error={'code': -32601, 'message': 'Method not found'})
    '''
)

_RAW_SERVER = textwrap.dedent(
    r'''
    import json
    import os
    import sys

    era = sys.argv[1]
    trace_path = sys.argv[2]
    if len(sys.argv) > 3:
        with open(sys.argv[3], 'w', encoding='utf-8') as pid_file:
            pid_file.write(str(os.getpid()))

    def send(request_id, *, result=None, error=None):
        message = {'jsonrpc': '2.0', 'id': request_id}
        if error is not None:
            message['error'] = error
        else:
            message['result'] = result
        sys.stdout.write(json.dumps(message, separators=(',', ':')) + '\n')
        sys.stdout.flush()

    with open(trace_path, 'a', encoding='utf-8', buffering=1) as trace:
        for line in sys.stdin:
            request = json.loads(line)
            method = request.get('method', '')
            trace.write(method + '\n')
            request_id = request.get('id')

            if request_id is None:
                continue

            if method == 'server/discover':
                if era == 'modern':
                    send(request_id, result={
                        'supportedVersions': ['2026-07-28'],
                        'resultType': 'complete', 'ttlMs': 0, 'cacheScope': 'private',
                        'capabilities': {'tools': {}},
                    })
                else:
                    send(request_id, error={
                        'code': -32601,
                        'message': 'Method not found',
                    })
            elif method == 'initialize':
                if era == 'modern':
                    send(request_id, error={
                        'code': -32022,
                        'message': 'initialize is not valid in MCP 2026-07-28',
                        'data': {'supported': ['2026-07-28']},
                    })
                else:
                    send(request_id, result={
                        'protocolVersion': '2025-11-25',
                        'capabilities': {'tools': {}},
                        'serverInfo': {
                            'name': 'raw-legacy',
                            'version': '1.0',
                        },
                    })
            elif method == 'tools/list':
                result = {'tools': [{
                    'name': 'echo_era',
                    'description': 'Return the negotiated fixture era.',
                    'inputSchema': {'type': 'object', 'properties': {}},
                }]}
                if era == 'modern':
                    result.update({
                        'ttlMs': 0,
                        'cacheScope': 'private',
                        'resultType': 'complete',
                    })
                send(request_id, result=result)
            elif method == 'tools/call':
                result = {
                    'content': [{'type': 'text', 'text': era + '-ok'}],
                    'isError': False,
                }
                if era == 'modern':
                    result['resultType'] = 'complete'
                send(request_id, result=result)
            else:
                send(request_id, error={
                    'code': -32601,
                    'message': 'Method not found: ' + method,
                })
    '''
)


# ── harness ──────────────────────────────────────────────────────────────────

def _host_params(**params):
    return {'owner_user_id': 1, **params}


class RustSession:
    """One recorded replay server driven by a ``RustMCPBridge``."""

    def __init__(self, scene, host, *, session=LIFE, name='life', extra=None):
        from lib.mcp.rust_host import RustMCPBridge
        self.scene, self.host, self.name = scene, host, name
        host.callbacks['mcp.config_rows'] = lambda params: {}
        self.config = {'command': scene.launcher(f'rs-{name}', 'life-mcp', session),
                       **(extra or {})}
        self.rs = RustMCPBridge(host, 1)
        self.rs.connect_server(name, dict(self.config))

    def methods(self):
        log = self.scene.tmp / f'rs-{self.name}.log'
        if not log.exists():
            return []
        return [json.loads(line)['method'] for line in log.read_text(encoding='utf-8').splitlines()]

    def pids(self):
        path = Path(f'{self.scene.tmp / ("rs-" + self.name + ".state")}.pids')
        return [int(p) for p in path.read_text().split()] if path.exists() else []

    def host_call(self, method, **params):
        return self.host.call(method, _host_params(**params), timeout=60)

    def call(self, tool, arguments=None, **options):
        return self.rs.call_tool(f'mcp__{self.name}__{tool}', arguments or {}, **options)

    def outcome(self, tool, arguments=None, **options):
        try:
            return ('ok', str(self.call(tool, arguments, **options)))
        except Exception as exc:  # noqa: BLE001 - the failure category is the evidence
            return ('error', type(exc).__name__)


@pytest.fixture
def session(scene, rust_host):
    made = RustSession(scene, rust_host)
    yield made
    made.rs.disconnect_all()


def _wait(predicate, timeout=10.0):
    deadline = time.monotonic() + timeout
    while not predicate():
        assert time.monotonic() < deadline, 'condition never held'
        time.sleep(0.02)


def _alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    try:
        with open(f'/proc/{pid}/stat', encoding='utf-8') as stat:
            return stat.read().rsplit(')', 1)[1].split()[0] != 'Z'
    except FileNotFoundError:
        return False


def _kill(pid):
    os.kill(pid, signal.SIGKILL)
    _wait(lambda: not _alive(pid))


# ── failure classification (by JSON-RPC code, never prose) ───────────────────

CODES = [
    (-32602, 'Invalid timeout parameter: expected a positive integer.'),
    (-32601, 'Unknown method connection closed.'),
    (-32601, '方法未找到'),
    (-32601, ''),
    (-32042, 'Upstream connection closed after business timeout.'),
    (-32001, "Request 'tools/call' timed out"),
    (-32001, '等待响应超时'),
    (-32000, '连接已关闭'),
    (-32000, 'Connection closed during timeout handling.'),
]


@pytest.mark.parametrize('code,message', CODES)
def test_failure_codes_classify_identically(rust_host, code, message):
    from lib.mcp.client._errors import (
        _is_call_timeout_error, _is_method_not_found, _is_peer_answered_error, _is_transport_dead_error,
    )
    from tests.mcp_protocol.test_mcp_recovery_classification import protocol_error
    error = protocol_error(code, message)
    expected = {
        'timeout': _is_call_timeout_error(error), 'dead': _is_transport_dead_error(error),
        'peer_answered': _is_peer_answered_error(error), 'method_not_found': _is_method_not_found(error),
    }
    got = rust_host.call('classify_error', {'code': code, 'message': message}, timeout=30)
    assert {k: got[k] for k in expected} == expected


@pytest.mark.parametrize('code', [True, False, '-32001', -32001.0])
def test_malformed_codes_are_no_protocol_reply(rust_host, code):
    from types import SimpleNamespace

    from lib.mcp.client._errors import _is_peer_answered_error
    error = RuntimeError('unclassified failure')
    error.error = SimpleNamespace(code=code)
    got = rust_host.call('classify_error', {'code': code, 'message': 'unclassified failure'}, timeout=30)
    assert got['peer_answered'] is _is_peer_answered_error(error) is False


# ── call health over recorded codes ──────────────────────────────────────────

@pytest.mark.parametrize('tool', ['peer_timeout', 'peer_timeout_cn'])
def test_recorded_timeout_codes_drive_the_degraded_gate(scene, rust_host, tool):
    from lib.mcp.types import MCP_DEGRADED_TIMEOUT_STREAK
    made = RustSession(scene, rust_host, extra={'timeout': 360})
    try:
        outcomes = [made.outcome(tool) for _ in range(MCP_DEGRADED_TIMEOUT_STREAK)]
        assert all(kind == 'error' for kind, _ in outcomes), outcomes
        fast = made.call(tool)
        assert 'degraded' in str(fast) and 'configured call budget: 360s' in str(fast)
        assert made.methods().count('tools/call') == MCP_DEGRADED_TIMEOUT_STREAK
    finally:
        made.rs.disconnect_all()


def test_a_declared_wait_extends_the_configured_budget(scene, rust_host):
    from lib.mcp.types import MCP_DEGRADED_TIMEOUT_STREAK
    made = RustSession(scene, rust_host, extra={'timeout': 360})
    try:
        for _ in range(MCP_DEGRADED_TIMEOUT_STREAK):
            made.outcome('watch', {'timeout_sec': 900})
        text = str(made.call('watch', {'timeout_sec': 900}))
        assert 'degraded' in text and 'configured call budget: 960s' in text
        assert made.methods().count('tools/call') == MCP_DEGRADED_TIMEOUT_STREAK
    finally:
        made.rs.disconnect_all()


@pytest.mark.parametrize('tool', ['peer_invalid'])
def test_answered_parameter_errors_neither_reconnect_nor_block_correction(session, tool):
    from lib.mcp.types import MCP_DEGRADED_TIMEOUT_STREAK
    outcomes = [session.outcome(tool) for _ in range(MCP_DEGRADED_TIMEOUT_STREAK + 1)]
    assert all(kind == 'error' for kind, _ in outcomes)
    assert session.methods().count('initialize') == 1, 'reconnected on an answered error'
    assert session.methods().count('tools/call') == MCP_DEGRADED_TIMEOUT_STREAK + 1
    assert session.outcome('invalid_then_ok')[0] == 'error'
    assert session.outcome('invalid_then_ok') == ('ok', 'corrected response')


def test_peer_answer_breaks_a_timeout_streak(scene, rust_host):
    from lib.mcp.types import MCP_DEGRADED_TIMEOUT_STREAK
    made = RustSession(scene, rust_host, extra={'timeout': 360})
    try:
        for _ in range(MCP_DEGRADED_TIMEOUT_STREAK - 1):
            made.outcome('peer_timeout')
        made.outcome('peer_invalid')
        assert made.outcome('peer_timeout')[0] == 'error'
        assert 'degraded' not in made.outcome('peer_timeout')[1]
    finally:
        made.rs.disconnect_all()


def test_tool_level_errors_never_count_as_timeouts(session):
    from lib.mcp.types import MCP_DEGRADED_TIMEOUT_STREAK
    for _ in range(MCP_DEGRADED_TIMEOUT_STREAK + 2):
        assert session.outcome('peer_invalid')[0] == 'error'
    assert session.methods().count('tools/call') == MCP_DEGRADED_TIMEOUT_STREAK + 2


def test_explicit_per_server_budget_still_bounds_the_call(scene, rust_host):
    from concurrent.futures import TimeoutError as FutureTimeout
    made = RustSession(scene, rust_host, extra={'timeout': 1})
    try:
        kind, name = made.outcome('slower')
        assert kind == 'error' and name in ('TimeoutError', FutureTimeout.__name__, 'MCPError', 'McpError'), name
    finally:
        made.rs.disconnect_all()


def test_unbudgeted_call_waits_past_the_handshake_phase(session):
    assert session.outcome('slow') == ('ok', 'slow-ok')


# ── replay after a dead transport ────────────────────────────────────────────

@pytest.mark.parametrize('tool,retry,replayed', [
    ('crash_read', None, True),
    ('crash_write', None, False),
    ('crash_write', True, True),
    ('crash_read', False, False),
])
def test_dead_transport_replay_follows_the_read_declaration(session, tool, retry, replayed):
    options = {} if retry is None else {'retry_on_disconnect': retry}
    kind, _ = session.outcome(tool, **options)
    assert (kind == 'ok') is replayed
    assert session.methods().count('initialize') == 2, 'did not reconnect'
    assert session.methods().count('tools/call') == (2 if replayed else 1)


def test_a_dead_transport_refreshes_the_catalog_without_replaying_the_call(session):
    assert session.outcome('crash')[0] == 'error'
    assert session.methods().count('initialize') == 2
    assert session.methods().count('tools/call') == 1
    assert session.rs.get_tool_info('mcp__life__read_doc') is not None


@pytest.mark.parametrize('value', ['false', 0, 1, [], {}])
def test_replay_override_must_be_a_host_boolean(session, value):
    with pytest.raises(Exception, match='retry_on_disconnect'):
        session.call('read_doc', {'doc': 'a'}, retry_on_disconnect=value)
    assert session.methods().count('tools/call') == 0


# ── liveness sweep, reconnects and the breaker ───────────────────────────────

def test_liveness_sweep_probes_with_uncached_tools_list_and_never_reconnects(session):
    for _ in range(3):
        session.host_call('sweep_once')
    methods = session.methods()
    assert methods.count('tools/list') >= 2, 'never probed'
    assert 'ping' not in methods, 'pinged a peer through an SDK-v2 style client'
    assert methods.count('initialize') == 1, 'reconnected a live peer'
    assert session.host_call('lifecycle_state', name='life')['probe_method'] == 'list_tools'


def test_a_killed_child_is_reconnected_by_the_sweep(session):
    _kill(session.pids()[-1])
    session.host_call('sweep_once')
    assert session.methods().count('initialize') == 2
    assert len(session.pids()) == 2 and _alive(session.pids()[-1])
    assert session.outcome('read_doc', {'doc': 'a'}) == ('ok', 'doc body')


def test_failed_reconnects_back_off_and_heal(session):
    shim = Path(session.config['command'])
    healthy = shim.read_text()
    shim.write_text('#!/bin/sh\nexit 3\n')
    _kill(session.pids()[-1])
    for attempt in (1, 2):
        with pytest.raises(Exception):
            session.host_call('reconnect_server', name='life')
        state = session.host_call('breaker_state', name='life')
        assert state['failures'] == attempt
        assert round(state['retry_in'] / 10) == 3 * 2 ** (attempt - 1)
    assert session.rs.list_servers() == []
    assert session.rs.get_tool_info('mcp__life__read_doc') is None
    shim.write_text(healthy)
    # A sweep inside the backoff leaves the server alone; after it, heals.
    session.host_call('sweep_once')
    assert session.host_call('breaker_state', name='life')['failures'] == 2
    session.host_call('advance_clock', seconds=61)
    session.host_call('sweep_once')
    assert session.host_call('breaker_state', name='life') is None
    assert session.outcome('read_doc', {'doc': 'a'}) == ('ok', 'doc body')


def _boot_connect_all_failing(scene, rust_host):
    from lib.mcp.rust_host import RustMCPBridge
    shim = Path(scene.launcher('rs-flaky', 'life-mcp', LIFE))
    shim.with_suffix('.good').write_text(shim.read_text())
    shim.write_text('#!/bin/sh\nexit 3\n')
    rows = {
        'flaky': {'command': str(shim), 'enabled': True},
        'off': {'command': 'never-launched', 'enabled': False},
    }
    rust_host.callbacks['mcp.config_rows'] = lambda params: rows
    rs = RustMCPBridge(rust_host, 1)
    assert rust_host.call('connect_all', _host_params(), timeout=60) == {}
    return rs, rows, shim


def test_a_failed_first_connect_is_retried_by_the_keepalive(scene, rust_host):
    rs, _rows, shim = _boot_connect_all_failing(scene, rust_host)
    try:
        assert rust_host.call('breaker_state', _host_params(name='flaky'), timeout=30)['failures'] == 1
        shim.write_text(shim.with_suffix('.good').read_text())
        rust_host.call('advance_clock', _host_params(seconds=31), timeout=30)
        rust_host.call('sweep_once', _host_params(), timeout=60)
        assert rust_host.call('breaker_state', _host_params(name='flaky'), timeout=30) is None
        assert [s['name'] for s in rs.list_servers()] == ['flaky']
    finally:
        rs.disconnect_all()


def test_a_server_disabled_since_boot_is_forgotten(scene, rust_host):
    rs, rows, _shim = _boot_connect_all_failing(scene, rust_host)
    try:
        rows['flaky']['enabled'] = False
        with pytest.raises(Exception, match='MCP server flaky is disabled'):
            rust_host.call('reconnect_server', _host_params(name='flaky'), timeout=60)
        assert rust_host.call('breaker_state', _host_params(name='flaky'), timeout=30) is None
        assert rust_host.call('lifecycle_state', _host_params(name='flaky'), timeout=30)['configured'] is False
    finally:
        rs.disconnect_all()


# ── idle parking ─────────────────────────────────────────────────────────────

def test_idle_stdio_server_exits_and_transparently_restarts(session):
    old = session.pids()[-1]
    session.host_call('advance_clock', seconds=MCP_STDIO_IDLE_SECONDS + 1)
    assert session.host_call('park_idle', name='life') is True
    _wait(lambda: not _alive(old))
    assert session.rs.list_servers()[0]['parked'] is True
    assert session.rs.get_tool_info('mcp__life__read_doc') is not None
    assert session.outcome('read_doc', {'doc': 'a'}) == ('ok', 'doc body')
    assert session.pids()[-1] != old and _alive(session.pids()[-1])
    assert session.rs.list_servers()[0]['parked'] is False


def test_idle_parking_skips_young_servers(session):
    assert session.host_call('park_idle', name='life') is False
    assert _alive(session.pids()[-1])


@pytest.mark.parametrize('keepalive', [0, 45])
def test_maintenance_parks_before_liveness_work(scene, mcp_host_binary, keepalive):
    from lib.mcp.rust_host import RustMCPHost
    host = RustMCPHost(mcp_host_binary, env={**os.environ, 'TOFU_MCP_KEEPALIVE_INTERVAL': str(keepalive)})
    try:
        host.call('configure', scene.host_settings(), timeout=30)
        made = RustSession(scene, host)
        made.host_call('advance_clock', seconds=24 * 60 * 60 + 1)
        made.host_call('sweep_once')
        assert made.rs.list_servers()[0]['parked'] is True
        after_connect = made.methods()[made.methods().index('tools/list') + 1:]
        assert 'tools/list' not in after_connect, 'probed a server it parks'
        assert made.methods().count('initialize') == 1
        made.rs.disconnect_all()
    finally:
        host.close()


# ── tools/list_changed and live schemas ──────────────────────────────────────

def test_list_changed_rebuilds_the_catalog_without_reconnect(session):
    generation = session.rs.tool_catalog_generation()
    assert session.rs.list_servers()[0]['tools_list_changed'] is True
    assert session.outcome('upgrade') == ('ok', 'upgraded')
    _wait(lambda: session.rs.get_tool_info('mcp__life__write_doc') is not None)
    assert session.rs.tool_catalog_generation() > generation
    assert session.methods().count('initialize') == 1
    assert set(session.rs.get_tool_info('mcp__life__read_doc')['input_schema']['properties']) == {'doc'}


def _docs_bridge(tmp_path, rust_host):
    from lib.mcp.rust_host import RustMCPBridge
    rust_host.callbacks['mcp.config_rows'] = lambda params: {}
    script = tmp_path / 'fake_docs_mcp.py'
    script.write_text(_DOCS_SERVER, encoding='utf-8')
    version = tmp_path / 'version'
    version.write_text('old', encoding='utf-8')
    config = {'transport': 'stdio', 'command': sys.executable,
              'args': [str(script), str(version)], 'enabled': True}
    rs = RustMCPBridge(rust_host, 7)
    rs.connect_server('docs', dict(config))
    return rs, script, version, config


def _script_pid(script):
    import psutil
    found = [p.pid for p in psutil.process_iter(['cmdline'])
             if any(str(script) == part for part in (p.info['cmdline'] or []))]
    assert found, f'{script} is not running'
    return found[0]


@pytest.mark.parametrize('path', ['recovery', 'crash', 'explicit'])
def test_every_reconnect_rereads_tool_definitions(tmp_path, rust_host, path):
    client, script, version, config = _docs_bridge(tmp_path, rust_host)
    try:
        props = client.get_tool_info('mcp__docs__read_doc')['openai_def']['function']['parameters']['properties']
        assert 'max_rows' in props
        version.write_text('new', encoding='utf-8')
        if path == 'recovery':
            rust_host.call('reconnect_server', {'owner_user_id': 7, 'name': 'docs'}, timeout=60)
        elif path == 'crash':
            _kill(_script_pid(script))
            with pytest.raises(Exception):
                client.call_tool('mcp__docs__ping', {})
        else:
            client.connect_server('docs', dict(config))
        props = client.get_tool_info('mcp__docs__read_doc')['openai_def']['function']['parameters']['properties']
        assert set(props) == {'doc'}
        assert str(client.call_tool('mcp__docs__read_doc', {'doc': '7'})) == 'doc 7 @new'
    finally:
        client.disconnect_all()


def test_task_calls_after_a_server_upgrade_use_the_live_schema(tmp_path, monkeypatch, rust_host):
    import lib.mcp
    from lib.tasks_pkg.handlers.tool_gateway import _executable_catalog
    from lib.tools.contracts import compile_execution_contract_documents
    from lib.tools.gateway import normalize_gateway_call
    client, _script, version, _config = _docs_bridge(tmp_path, rust_host)
    try:
        monkeypatch.setattr(lib.mcp, 'get_bridge', lambda owner, client=client: client)
        catalog = client.get_openai_tool_defs()
        task = {'_userId': 7, '_executable_tool_catalog': catalog,
                '_toolContractDocumentsByName': compile_execution_contract_documents(catalog, namespace='docs')}
        version.write_text('new', encoding='utf-8')
        rust_host.call('advance_clock', {'owner_user_id': 7, 'seconds': MCP_STDIO_IDLE_SECONDS + 1}, timeout=30)
        assert rust_host.call('park_idle', {'owner_user_id': 7, 'name': 'docs'}, timeout=30) is True
        assert str(client.call_tool('mcp__docs__ping', {})) == 'pong @new'
        call, error = normalize_gateway_call(
            {'name': 'mcp__docs__read_doc', 'arguments': {'doc': '42'}},
            catalog=_executable_catalog(task), namespace_by_name={}, gateway_call_id='gw', index=0,
            source='execute_calls', contract_documents_by_name=task['_toolContractDocumentsByName'])
        assert error is None and call['_normalized_arguments'] == {'doc': '42'}
        assert str(client.call_tool('mcp__docs__read_doc', call['_normalized_arguments'])) == 'doc 42 @new'
        generation = client.tool_catalog_generation()
        client.disconnect_all()
        assert client.tool_catalog_generation() > generation
    finally:
        client.disconnect_all()


# ── protocol negotiation and the compatibility notice ───────────────────────

@pytest.mark.parametrize('era,expected_version,expected_notice,expected_impl,expected_trace', [
    ('modern', '2026-07-28', None, '', ['server/discover', 'tools/list']),
    ('legacy', '2025-11-25', {
        'kind': 'legacy_protocol',
        'protocol_version': '2025-11-25',
        'target_protocol': '2026-07-28',
        'update_recommended': True,
        'blocking': False,
    }, 'raw-legacy', ['server/discover', 'initialize']),
])
def test_protocol_negotiation_and_compatibility_notice(
    tmp_path, rust_host, era, expected_version, expected_notice, expected_impl, expected_trace,
):
    from lib.mcp.rust_host import RustMCPBridge
    server = tmp_path / f'raw_{era}_mcp.py'
    server.write_text(_RAW_SERVER, encoding='utf-8')
    client = RustMCPBridge(rust_host, 1)
    trace = tmp_path / f'{era}.trace'
    try:
        client.connect_server(era, {'transport': 'stdio', 'command': sys.executable,
                                    'args': [str(server), era, str(trace)], 'enabled': True})
        result = str(client.call_tool(f'mcp__{era}__echo_era', {}))
        row = client.list_servers()[0]
        assert result == f'{era}-ok'
        assert row['protocol_version'] == expected_version
        assert row['sdk_generation'] == 2
        assert row['compatibility_notice'] == expected_notice
        assert row['server_impl_name'] == expected_impl
        assert trace.read_text().splitlines()[:2] == expected_trace
    finally:
        client.disconnect_all()


# ── shutdown ─────────────────────────────────────────────────────────────────

def test_shutdown_disposes_every_child_and_admits_no_call(scene, mcp_host_binary):
    from lib.mcp.rust_host import RustMCPBridge, RustMCPHost
    host = RustMCPHost(mcp_host_binary, env=dict(os.environ))
    host.call('configure', scene.host_settings(), timeout=30)
    host.callbacks['mcp.config_rows'] = lambda params: {}
    rs = RustMCPBridge(host, 1)
    names = ('one', 'two')
    for name in names:
        rs.connect_server(name, {'command': scene.launcher(f'rs-{name}', 'life-mcp', LIFE)})

    pids = [int(Path(f'{scene.tmp / ("rs-" + n + ".state")}.pids').read_text().split()[-1]) for n in names]
    rs.disconnect_all()
    assert not any(_alive(pid) for pid in pids), 'left a child running'
    with pytest.raises(Exception, match='not connected'):
        rs.call_tool('mcp__one__read_doc', {'doc': 'a'})
    # The host's own exit disposes a child it still owns.
    rs.connect_server('three', {'command': scene.launcher('rs-three', 'life-mcp', LIFE)})
    child = int(Path(f'{scene.tmp / "rs-three.state"}.pids').read_text().split()[-1])
    assert host.close() == 0
    _wait(lambda: not _alive(child))


# ── tools/list_changed on a 2026-07-28 session ──────────────────────────────

_MODERN_LIST_CHANGED_SERVER = r'''
import json, sys
tools = [{'name': 'upgrade', 'description': 'Add a tool.', 'inputSchema': {'type': 'object', 'properties': {}}}]

def send(message):
    sys.stdout.write(json.dumps(message) + '\n')
    sys.stdout.flush()

for line in sys.stdin:
    request = json.loads(line)
    method, request_id = request.get('method', ''), request.get('id')
    if request_id is None:
        continue
    if method == 'server/discover':
        send({'jsonrpc': '2.0', 'id': request_id, 'result': {
            'supportedVersions': ['2026-07-28'], 'capabilities': {'tools': {'listChanged': True}},
            'serverInfo': {'name': 'modern-lc', 'version': '1.0'},
            'resultType': 'complete', 'ttlMs': 0, 'cacheScope': 'private'}})
    elif method == 'tools/list':
        send({'jsonrpc': '2.0', 'id': request_id, 'result': {
            'tools': tools, 'resultType': 'complete', 'ttlMs': 0, 'cacheScope': 'private'}})
    elif method == 'tools/call':
        if len(tools) == 1:
            tools.append({'name': 'added', 'description': 'New.', 'inputSchema': {'type': 'object', 'properties': {}}})
        send({'jsonrpc': '2.0', 'method': 'notifications/tools/list_changed'})
        send({'jsonrpc': '2.0', 'id': request_id, 'result': {
            'content': [{'type': 'text', 'text': 'upgraded'}], 'resultType': 'complete'}})
    else:
        send({'jsonrpc': '2.0', 'id': request_id, 'error': {'code': -32601, 'message': 'Method not found'}})
'''


def test_list_changed_on_a_2026_07_28_session_refreshes_catalog(tmp_path, rust_host):
    from lib.mcp.rust_host import RustMCPBridge
    server = tmp_path / 'modern_list_changed.py'
    server.write_text(_MODERN_LIST_CHANGED_SERVER, encoding='utf-8')
    rust_host.callbacks['mcp.config_rows'] = lambda params: {}
    config = {'transport': 'stdio', 'command': sys.executable, 'args': [str(server)], 'enabled': True}
    client = RustMCPBridge(rust_host, 1)
    try:
        client.connect_server('modern', dict(config))
        row = client.list_servers()[0]
        assert row['protocol_version'] == '2026-07-28'
        assert row['tools_list_changed'] is True
        generation = client.tool_catalog_generation()
        assert str(client.call_tool('mcp__modern__upgrade', {})) == 'upgraded'
        _wait(lambda: client.get_tool_info('mcp__modern__added') is not None)
        assert client.tool_catalog_generation() > generation
    finally:
        client.disconnect_all()
