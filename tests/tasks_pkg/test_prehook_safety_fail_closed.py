"""Safety pre-hooks fail closed; ordinary optional hooks retain tolerance.

The URL policy is an operator ban enforced by the registered common pre-tool
hook. Fault injection targets the live matcher (`_first_blocked_url`) or a
real entry in `tool_hooks._pre_hooks`, never a helper that has left the hook
call chain. A policy read/evaluation failure must never become permission
before a provider request or a queue/command effect. Ordinary in-process
extension hooks without the fail-closed marker remain optional observers.
Every provider, queue, URL and identity below is synthetic; no network or
browser is opened.
"""
from __future__ import annotations

import json
import socket
import threading
from types import SimpleNamespace

import pytest

from lib.identity import PrincipalContext
from lib.llm.llm_errors import AbortedError
from lib.tasks_pkg import tool_hooks
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline, parse_tool_calls
from lib.tools.contracts import ToolContractV2

pytestmark = pytest.mark.unit

_SECRET_URL = 'https://private.example/query'
_FAILURE_TEXT = f'synthetic policy parser saw secret {_SECRET_URL}'


@pytest.fixture(autouse=True)
def no_network(monkeypatch):
    def forbidden(*_args, **_kwargs):
        raise AssertionError('safety-hook tests forbid network and DNS')

    monkeypatch.setattr(socket.socket, 'connect', forbidden)
    monkeypatch.setattr(socket.socket, 'connect_ex', forbidden)
    monkeypatch.setattr(socket, 'create_connection', forbidden)
    monkeypatch.setattr(socket, 'getaddrinfo', forbidden)


@pytest.fixture
def pre_hook_registry(monkeypatch):
    """Restore the real registry after a test registers or replaces entries."""
    snapshot = list(tool_hooks._pre_hooks)
    yield
    tool_hooks._pre_hooks[:] = snapshot


def _contract(name, *, permission='read'):
    idempotency = 'read_only' if permission == 'read' else 'non_idempotent'
    return ToolContractV2(
        name=name, parameters={'type': 'object', 'properties': {}},
        model_description='Synthetic pre-hook boundary.', permission=permission,
        idempotency=idempotency).search_document()


class _Counters:
    def __init__(self):
        self.provider = []
        self.queue = []


def _task(name, *, owner=1, counters):
    def handler(task, tc, fn_name, call_id, arguments, number, row, cfg,
                project_path, project_enabled, all_tools=None):
        counters.queue.append((call_id, dict(arguments)))
        return call_id, 'QUEUE-RAN', False

    return {
        'id': f'prehook-{name}-{owner}', 'convId': f'conv-{name}-{owner}',
        '_userId': owner,
        '_principalContext': PrincipalContext.user(
            subject_id=f'user:{owner}', owner_user_id=owner).to_payload(),
        'status': 'running', 'aborted': False, 'model': 'fixture',
        'events': [], 'events_lock': threading.Lock(), '_attended': False,
        'toolRounds': [], 'lastUserQuery': 'synthetic safety boundary',
        'config': {'autoApply': True, 'tools': {'resultEnvelope': 'legacy'}},
        '_tool_env': SimpleNamespace(
            resolve=lambda requested: handler if requested == name else None,
            write_names=frozenset({name}) if name == 'run_command' else frozenset(),
            idempotent_names=frozenset({name}) if name != 'run_command' else frozenset(),
            confirmation_names=frozenset()),
        '_toolContractDocumentsByName': {name: _contract(
            name, permission='write' if name == 'run_command' else 'read')},
    }


def _call(name, arguments, call_id='synthetic-call'):
    return {'id': call_id, 'type': 'function', 'function': {
        'name': name, 'arguments': json.dumps(arguments)}}


def _run_pipeline(task, call):
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    parsed, _ = parse_tool_calls(
        assistant, task, round_num=0, tool_round_num=0, project_enabled=False)
    assert len(parsed) == 1 and parsed[0][6] is None, parsed
    messages = [assistant]
    execute_tool_pipeline(
        task, parsed, cfg=task['config'], project_path=None,
        project_enabled=False, tool_list=[], messages=messages,
        all_search_results_text=[], round_num=0, model='fixture')
    return parsed[0][5], str(messages[-1].get('content', ''))


def _fail_matcher(*_args, **_kwargs):
    """Fail at the matcher the live URL hook actually calls."""
    raise RuntimeError(_FAILURE_TEXT)


def _assert_fail_closed(result):
    assert result is not None
    assert result.action == 'block'
    assert 'safety policy' in result.message.lower()
    assert 'not executed' in result.message.lower()
    assert 'secret' not in result.message.lower()
    assert 'private.example' not in result.message.lower()


def _assert_refused_before_effects(row, content, counters):
    """The specification a fail-open runner mutation must violate."""
    assert counters.queue == []
    assert row['status'] == 'rejected'
    assert 'safety policy' in content.lower()
    assert 'secret' not in content.lower()
    assert 'private.example' not in content.lower()


def test_registered_url_hook_is_marked_and_fails_closed(monkeypatch, caplog):
    """The live registered entry (not a dead helper) handles a matcher failure."""
    assert tool_hooks._blocked_url_hook in tool_hooks._pre_hooks
    assert tool_hooks._is_fail_closed_pre_hook(tool_hooks._blocked_url_hook)
    monkeypatch.setattr('lib.search.url_access._first_blocked_url', _fail_matcher)

    with caplog.at_level('ERROR', logger=tool_hooks.logger.name):
        result = tool_hooks.run_pre_hooks('fetch_url', {'url': _SECRET_URL}, {})
    _assert_fail_closed(result)
    assert 'private.example' not in caplog.text
    assert 'secret' not in caplog.text


def test_registered_fail_closed_entry_exception_blocks_without_echo(
        monkeypatch, pre_hook_registry):
    """A real fail-closed entry that raises is refused by the common runner."""
    def broken(*_args, **_kwargs):
        raise RuntimeError(_FAILURE_TEXT)

    tool_hooks.register_pre_hook(broken, fail_closed=True)
    result = tool_hooks.run_pre_hooks('fetch_url', {'url': _SECRET_URL}, {})
    _assert_fail_closed(result)


def test_unreadable_url_settings_blocks_without_echo(monkeypatch):
    def unreadable():
        raise OSError(_FAILURE_TEXT)

    monkeypatch.setattr('lib.search.url_access._entries', unreadable)
    result = tool_hooks._blocked_url_hook('fetch_url', {'url': _SECRET_URL}, {})
    _assert_fail_closed(result)


@pytest.mark.parametrize('path', ['streaming-prefetch', 'serial', 'command-queue'])
def test_policy_failure_precedes_real_effect_paths(monkeypatch, path):
    """All three real execution paths stop before provider/queue effects."""
    from lib.tasks_pkg.handlers.search import _core
    from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator

    monkeypatch.setattr('lib.search.url_access._first_blocked_url', _fail_matcher)
    provider = []

    def fake_fetch(url, user_question=''):
        provider.append(url)
        return {'url': url, 'page_content': 'SHOULD-NOT-RUN', 'is_pdf': False,
                'raw_chars': 0, 'filtered_chars': 0, 'error_msg': None}
    monkeypatch.setattr(_core, '_fetch_url_one', fake_fetch)

    counters = _Counters()
    if path == 'command-queue':
        task = _task('run_command', owner=7, counters=counters)
        call = _call('run_command', {'command': f'curl {_SECRET_URL}'})
    else:
        task = _task('fetch_url', owner=1, counters=counters)
        call = _call('fetch_url', {'url': _SECRET_URL})

    accumulator = None
    try:
        if path == 'streaming-prefetch':
            accumulator = StreamingToolAccumulator(task, project_path=None, round_num=0)
            accumulator.on_tool_call_ready(call)
            assert accumulator.submitted_count == 0
            assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
            accumulator.reconcile_announced_rounds(assistant)
            assert accumulator.inject_into_cache(task) == 0
        row, content = _run_pipeline(task, call)
    finally:
        if accumulator is not None:
            accumulator.close(wait=True)

    assert provider == []
    _assert_refused_before_effects(row, content, counters)


@pytest.mark.parametrize('owner', [1, 2])
def test_url_hook_failure_is_owner_isolated(monkeypatch, owner):
    monkeypatch.setattr('lib.search.url_access._first_blocked_url', _fail_matcher)
    counters = _Counters()
    task = _task('fetch_url', owner=owner, counters=counters)
    row, content = _run_pipeline(task, _call('fetch_url', {'url': _SECRET_URL}))
    _assert_refused_before_effects(row, content, counters)


def test_safety_hook_cancellation_propagates(monkeypatch, pre_hook_registry):
    def cancel(*_args, **_kwargs):
        raise AbortedError('synthetic stop')

    tool_hooks.register_pre_hook(cancel, fail_closed=True)
    with pytest.raises(AbortedError):
        tool_hooks.run_pre_hooks('fetch_url', {'url': 'https://public.example'}, {})


def test_ordinary_hook_failure_remains_optional(pre_hook_registry):
    def optional(*_args, **_kwargs):
        raise RuntimeError('synthetic optional observer unavailable')

    tool_hooks.register_pre_hook(optional)
    assert tool_hooks.run_pre_hooks(
        'fetch_url', {'url': 'https://public.example'}, {}) is None


def test_fail_open_runner_mutation_makes_the_specification_red(
        monkeypatch, pre_hook_registry):
    """Negative control: the old swallow-every-exception handling must fail the spec."""
    def broken(*_args, **_kwargs):
        raise RuntimeError(_FAILURE_TEXT)

    tool_hooks.register_pre_hook(broken, fail_closed=True)
    # Mutation: treat every entry as the old optional observer.
    monkeypatch.setattr(tool_hooks, '_is_fail_closed_pre_hook', lambda _hook: False)
    counters = _Counters()
    task = _task('fetch_url', owner=1, counters=counters)
    row, content = _run_pipeline(task, _call('fetch_url', {'url': _SECRET_URL}))
    # The mutated runner lets the call reach its handler; the security
    # specification therefore fails exactly at the no-effect assertion.
    assert len(counters.queue) == 1
    with pytest.raises(AssertionError):
        _assert_refused_before_effects(row, content, counters)


def test_explicit_block_and_no_rule_contract_remain_unchanged(monkeypatch):
    import lib
    from lib.search.url_access import url_argument_blocklist_hook

    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'banned.example'}, raising=False)
    blocked = url_argument_blocklist_hook(
        'fetch_url', {'url': 'https://banned.example/page'}, {})
    assert blocked is not None and blocked.action == 'block'
    assert 'skip_domains' in blocked.message

    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set(), raising=False)
    assert url_argument_blocklist_hook(
        'fetch_url', {'url': 'https://public.example/page'}, {}) is None


def test_explicit_ban_precedes_the_handler(monkeypatch):
    import lib

    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'banned.example'}, raising=False)
    counters = _Counters()
    task = _task('fetch_url', owner=1, counters=counters)
    row, content = _run_pipeline(
        task, _call('fetch_url', {'url': 'https://banned.example/page'}))
    assert counters.queue == []
    assert row['status'] == 'rejected'
    assert 'skip_domains' in content


def test_normal_allow_reaches_the_handler_once(monkeypatch):
    import lib

    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set(), raising=False)
    counters = _Counters()
    task = _task('fetch_url', owner=1, counters=counters)
    row, content = _run_pipeline(
        task, _call('fetch_url', {'url': 'https://public.example/page'}))
    assert counters.queue and len(counters.queue) == 1
    assert row['status'] == 'done' and 'QUEUE-RAN' in content


def test_ban_change_or_revocation_is_read_per_call(monkeypatch):
    import lib
    from lib.search.url_access import url_argument_blocklist_hook

    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'first.example'}, raising=False)
    assert url_argument_blocklist_hook(
        'fetch_url', {'url': 'https://first.example/page'}, {}).action == 'block'
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set(), raising=False)
    assert url_argument_blocklist_hook(
        'fetch_url', {'url': 'https://first.example/page'}, {}) is None
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'second.example'}, raising=False)
    assert url_argument_blocklist_hook(
        'fetch_url', {'url': 'https://second.example/page'}, {}).action == 'block'
    assert url_argument_blocklist_hook(
        'fetch_url', {'url': 'https://first.example/page'}, {}) is None
