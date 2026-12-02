"""The Rust retry/deadline decisions match the Python storage owners.

Phase 3a of ``docs/RUST_REWRITE_EVIDENCE.md``: ``packages/tofu-storage-client``
now owns the pure decision tables of ``lib/storage/retry.py`` and
``lib/storage/deadline_policy.py`` plus the attempt classification shared by
the storage clients. Python remains the oracle.

One committed case table (``tests/fixtures/storage_policy_cases.json``) is
replayed twice: through the real Python owners (with clock, abort and
observation seams injected) and through the crate's ``tofu-storage-policy``
driver. Any decision difference fails the test. The driver is built the same
way as the existing Rust differential driver, so no Python binding is needed
and no runtime traffic changes.
"""
from __future__ import annotations

import json
import math
import subprocess
import threading
import types
from pathlib import Path

import pytest

from lib.storage import client as storage_client
from lib.storage import deadline_policy
from lib.storage import retry as retry_module
from lib.storage import v2_client as v2_module
from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client
from tests.support.storage_policy_binary import ensure_storage_client_policy

pytestmark = [pytest.mark.unit, pytest.mark.serial]

_ROOT = Path(__file__).resolve().parents[2]
_CASES = _ROOT / 'tests/fixtures/storage_policy_cases.json'


def _load_cases() -> dict:
    return json.loads(_CASES.read_text(encoding='utf-8'))


@pytest.fixture(scope='module')
def native_decisions() -> dict:
    driver = ensure_storage_client_policy(_ROOT)
    if driver is None:
        pytest.skip('no cargo to build packages/tofu-storage-client '
                    '(set TOFU_STORAGE_POLICY_BIN)')
    completed = subprocess.run(
        [str(driver), str(_CASES)],
        check=False, capture_output=True, text=True, timeout=120)
    assert completed.returncode == 0, completed.stderr
    return json.loads(completed.stdout)


def test_the_case_table_covers_every_decision_branch() -> None:
    cases = _load_cases()
    present = {
        case['branch']
        for section in ('classic_retry', 'transient_retry', 'v2_retry',
                        'live_authority', 'deadline')
        for case in cases[section]
    }
    assert set(cases['required_branches']) <= present


_OPERATIONS = {
    'query': 'turn.events.list',
    'command': 'turn.event.append',
    'maintenance': 'turn.repair',
    'metrics': 'system.metrics',
}


def _classic_oracle(case: dict, monkeypatch: pytest.MonkeyPatch) -> dict:
    """Drive the real ``StorageClient._call`` loop with a scripted attempt."""
    clock = types.SimpleNamespace(now=100.0, slept=[])

    def sleep(delay):
        clock.slept.append(delay)
        clock.now += delay

    monkeypatch.setattr(storage_client, 'time', types.SimpleNamespace(
        monotonic=lambda: clock.now, sleep=sleep))
    monkeypatch.setattr(storage_client, 'random', types.SimpleNamespace(
        uniform=lambda *_args: 0.0))
    monkeypatch.setattr(storage_client, '_native', None)
    monkeypatch.setattr(storage_client, '_record_rpc', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(
        storage_client, 'observe_storage_service', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(
        storage_client, 'retry_log_throttle',
        lambda: types.SimpleNamespace(allow=lambda *_args: False))

    client = object.__new__(storage_client.StorageClient)
    client._timeout = case.get('client_timeout', 5.0)
    client._read_attempts = case['attempts']
    client._transport_metrics_lock = threading.Lock()
    client._pre_dispatch_command_retries = 0
    client._pre_dispatch_command_retry_exhaustions = 0
    script = list(case['script'])
    attempts = []

    def attempt(_kind, _operation, _payload, **_kwargs):
        attempts.append(len(attempts))
        item = script.pop(0) if script else {'outcome': 'ok'}
        if item['outcome'] == 'ok':
            return 'ok'
        raise StorageError(
            item['code'],
            item.get('message', 'x'),
            bool(item.get('retryable', True)),
            item.get('retry_after_ms'),
            request_not_dispatched=item.get('request_not_dispatched') is True,
        )

    client._attempt = attempt
    kind = case['kind']
    cancellation = (types.SimpleNamespace(cancelled=True)
                    if case.get('cancelled') else None)
    try:
        client._call(
            kind, _OPERATIONS[kind], None,
            deadline=case.get('deadline'),
            command_id='fixture-command' if kind == 'command' else None,
            cancellation=cancellation)
        outcome = {'outcome': 'ok'}
    except StorageError as error:
        outcome = {
            'outcome': 'error',
            'code': error.code,
            'request_not_dispatched': error.request_not_dispatched,
        }
    return {
        'name': case['name'],
        'attempts': attempts,
        'slept': clock.slept,
        **outcome,
    }


def test_classic_retry_decisions_match_the_python_client(
        native_decisions, monkeypatch) -> None:
    expected = [
        _classic_oracle(case, monkeypatch)
        for case in _load_cases()['classic_retry']
    ]
    assert native_decisions['classic_retry'] == expected


def _transient_oracle(case: dict) -> dict:
    """Drive the real ``call_with_transient_retry`` schedule."""
    clock = types.SimpleNamespace(slept=[])

    class Abort:
        def __init__(self) -> None:
            self.abort = bool(case.get('aborted_during_wait'))

        def wait(self, timeout=None):
            if self.abort:
                return True
            clock.slept.append(timeout)
            return False

    script = list(case['script'])
    calls = []

    def operation():
        calls.append(1)
        outcome = script.pop(0) if script else 'ok'
        if outcome == 'transient':
            raise StorageError('database_timeout', 'deadline_elapsed', False)
        if outcome == 'non_transient':
            raise StorageError('database_forbidden', 'scope', False)
        return 'ok'

    try:
        retry_module.call_with_transient_retry(
            operation, delays=tuple(case['delays']), abort_event=Abort())
        outcome = {'outcome': 'ok'}
    except StorageError as error:
        outcome = {'outcome': 'error', 'code': error.code}
    return {
        'name': case['name'],
        'attempts': len(calls),
        'slept': clock.slept,
        **outcome,
    }


def test_transient_retry_schedule_matches_the_python_owner(native_decisions) -> None:
    expected = [
        _transient_oracle(case)
        for case in _load_cases()['transient_retry']
    ]
    assert native_decisions['transient_retry'] == expected


def _v2_oracle(case: dict, monkeypatch: pytest.MonkeyPatch) -> dict:
    """Drive the real ``StorageV2Client._call`` replay table."""
    clock = types.SimpleNamespace(now=100.0, slept=[])

    def sleep(delay):
        clock.slept.append(delay)
        clock.now += delay

    monkeypatch.setattr(v2_module, 'time', types.SimpleNamespace(
        monotonic=lambda: clock.now, time=lambda: clock.now, sleep=sleep))
    monkeypatch.setattr(v2_module, 'random', types.SimpleNamespace(
        uniform=lambda *_args: 0.0))
    monkeypatch.setattr(v2_module, '_record_rpc', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(
        v2_module, 'observe_storage_service', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(v2_module, '_warn_slow_rpc', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(
        v2_module, 'retry_log_throttle',
        lambda: types.SimpleNamespace(allow=lambda *_args: False))

    client = StorageV2Client(
        '127.0.0.1', 1, b's' * 48, owner_id=1, tenant_id=1,
        timeout=case.get('client_timeout', 5.0),
        read_attempts=case['attempts'])
    script = list(case['script'])
    attempts = []

    def attempt(_operation, _payload, **_kwargs):
        attempts.append(len(attempts))
        item = script.pop(0) if script else {'outcome': 'ok'}
        if item['outcome'] == 'ok':
            return 'ok'
        if item.get('connection_closed'):
            raise v2_module._ConnectionClosedError(
                'database_unavailable', 'closed', True, 50)
        raise StorageError(
            item['code'], 'x', bool(item.get('retryable', True)),
            item.get('retry_after_ms'),
            request_not_dispatched=item.get('request_not_dispatched') is True)

    client._attempt = attempt
    kind = case['kind']
    cancellation = (types.SimpleNamespace(cancelled=True)
                    if case.get('cancelled') else None)
    try:
        client._call(
            kind, _OPERATIONS[kind], None,
            deadline=None,
            command_id='fixture-command' if kind != 'query' else None,
            cancellation=cancellation)
        outcome = {'outcome': 'ok'}
    except StorageError as error:
        outcome = {
            'outcome': 'error',
            'code': error.code,
            'request_not_dispatched': error.request_not_dispatched,
        }
    finally:
        client.close()
    return {
        'name': case['name'],
        'attempts': attempts,
        'slept': clock.slept,
        **outcome,
    }


def test_v2_retry_growth_and_replay_match_the_python_client(
        native_decisions, monkeypatch) -> None:
    expected = [
        _v2_oracle(case, monkeypatch)
        for case in _load_cases()['v2_retry']
    ]
    assert native_decisions['v2_retry'] == expected


def _deadline_oracle(case: dict, monkeypatch: pytest.MonkeyPatch) -> dict:
    """Drive the real ``StorageServiceObservations`` / write deadline."""
    observations = deadline_policy.StorageServiceObservations(
        window=case.get('window', 64),
        operation_limit=case.get('operation_limit', 64))
    monkeypatch.setattr(
        deadline_policy, '_PROCESS_OBSERVATIONS', observations)
    for item in case['observations']:
        for _ in range(item.get('repeat', 1)):
            observations.observe(
                item['kind'], item['operation'], item['seconds'])
    queries = []
    for query in case['queries']:
        queries.append({
            'estimate': observations.estimate(query['kind'], query['operation']),
            'deadline': deadline_policy.storage_write_deadline(
                query['operation'],
                kind=query['kind'],
                floor_seconds=query.get('floor_seconds'),
                ceiling_seconds=query.get('ceiling_seconds')),
        })
    return {'name': case['name'], 'queries': queries}


def test_live_authority_budget_matches_the_python_owner(native_decisions) -> None:
    budget = v2_module._LIVE_AUTHORITY_RETRY_BUDGET_S
    expected = []
    for case in _load_cases()['live_authority']:
        total = float(case['elapsed']) + float(case['pause'])
        expected.append({
            'name': case['name'],
            'fits': (budget is not None and math.isfinite(total) and total < budget),
        })
    assert native_decisions['live_authority'] == expected


def test_observed_service_deadline_matches_the_python_owner(
        native_decisions, monkeypatch) -> None:
    expected = [
        _deadline_oracle(case, monkeypatch)
        for case in _load_cases()['deadline']
    ]
    assert native_decisions['deadline'] == expected
