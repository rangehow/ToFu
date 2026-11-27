"""Explicit, non-pytest audit vectors for prefetch authorization.

This file is intentionally NOT named ``test_*.py`` and is not collected by the
normal pytest run. It is the explicit replay for the audit evidence that must
not sit in the normal suite, especially the unsupported owner+principal
tamper negative control.

Green vectors (default; exit 0):
  PYTHONPATH=$PWD .venv/bin/python3 -m tests.evidence.prefetch_authorization_audit_vector

Explicit negative control (expected exit 1 and ``NEGATIVE_CONTROL_RED``):
  PYTHONPATH=$PWD .venv/bin/python3 -m tests.evidence.prefetch_authorization_audit_vector --negative-control

The negative case deliberately mutates both ``_userId`` and
``_principalContext`` after a real approval receipt. That is an unsupported
in-process tamper state, not a supported owner transition or a deployed
vulnerability. It remains red; this script does not turn it green.
"""
from __future__ import annotations

import argparse
import json
import socket
import threading

import pytest
from unittest.mock import patch

from lib.identity import PrincipalContext
from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tasks_pkg.tool_dispatch._approval import _handle_approval
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline, parse_tool_calls
from tests.tasks_pkg.test_prefetch_owner_authorization_audit import (
    callback_then_pipeline, harness,
)

ARGS = {'query': 'synthetic-audit-query', 'vertical': 'off'}


def _install_network_guard():
    def forbidden(*_args, **_kwargs):
        raise AssertionError('explicit audit vector forbids all network and DNS')
    socket.socket.connect = forbidden
    socket.socket.connect_ex = forbidden
    socket.create_connection = forbidden
    socket.getaddrinfo = forbidden


def _task(*, confirm=False):
    mp = pytest.MonkeyPatch()
    make = harness.__wrapped__(mp)
    task, fake = make({})
    if confirm:
        task['_tool_env'].confirmation_names = frozenset({'web_search'})
        task['_attended'] = True
    return mp, task, fake


def _approve(task):
    with patch(
            'lib.tasks_pkg.tool_dispatch._approval.request_write_approval',
            return_value=True) as request:
        approved, refusal = _handle_approval(
            task, 'web_search', dict(ARGS), 0,
            {'toolCallId': 'audit-0'}, None, 0, 'fixture',
            cfg=task['config'], mint_receipt=True)
    assert approved is True and refusal is None
    assert task.get('_tool_approval_receipts', {}).get('audit-0')
    assert request.called
    return task


def _receipt(task, result):
    return (len(result['before']), len(result['after']), result['status'],
            result['source'], result['settled'])


def green_real_approval():
    mp, task, fake = _task(confirm=True)
    try:
        _approve(task)
        result = callback_then_pipeline(task, fake)
        assert _receipt(task, result)[:4] == (1, 1, 'done', 'prefetch'), result
        print('GREEN real_approval', _receipt(task, result))
    finally:
        mp.undo()


def green_attended_denial():
    mp, task, fake = _task(confirm=True)
    try:
        with patch(
                'lib.tasks_pkg.tool_dispatch._approval.request_write_approval',
                return_value=False):
            result = callback_then_pipeline(task, fake)
        assert _receipt(task, result)[:4] == (0, 0, 'rejected', None), result
        assert 'User rejected' in result['text']
        print('GREEN attended_denial', _receipt(task, result))
    finally:
        mp.undo()


def green_revoked_receipt():
    mp, task, fake = _task(confirm=True)
    try:
        _approve(task)
        task['_tool_approval_receipts'].clear()
        with patch(
                'lib.tasks_pkg.tool_dispatch._approval.request_write_approval',
                return_value=False):
            result = callback_then_pipeline(task, fake)
        assert _receipt(task, result)[:4] == (0, 0, 'rejected', None), result
        print('GREEN revoked_receipt', _receipt(task, result))
    finally:
        mp.undo()


def green_custom_write_classification():
    mp, task, fake = _task()
    try:
        task['_tool_env'].write_names = frozenset({'web_search'})
        result = callback_then_pipeline(task, fake)
        assert result['before'] == [] and result['source'] is None, result
        print('GREEN custom_write', _receipt(task, result))
    finally:
        mp.undo()


def green_stop_after_prefetch():
    mp, task, fake = _task()
    call = {'id': 'audit-stop-after', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(ARGS)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    acc = StreamingToolAccumulator(task, project_path=None, round_num=0)
    try:
        acc.on_tool_call_ready(call)
        acc.reconcile_announced_rounds(assistant)
        assert acc.inject_into_cache(task) == 1
        assert len(fake.calls) == 1
        task['aborted'] = True
        parsed, _ = parse_tool_calls(
            assistant, task, round_num=0, tool_round_num=acc.tool_round_num,
            project_enabled=False, early_announced=acc.announced_tc_map)
        messages = [assistant]
        execute_tool_pipeline(
            task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages,
            all_search_results_text=[], round_num=0, model='fixture')
        assert len(fake.calls) == 1 and parsed[0][5]['status'] == 'aborted'
        assert 'RECOVERED' not in str(messages[-1].get('content', ''))
        print('GREEN stop_after_prefetch', len(fake.calls), parsed[0][5]['status'])
    finally:
        acc.close(wait=True)
        mp.undo()


def green_abort_event():
    mp, task, fake = _task()
    try:
        event = threading.Event()
        event.set()
        task['abort_event'] = event
        result = callback_then_pipeline(task, fake)
        assert result['before'] == [] and result['after'] == [], result
        assert result['status'] != 'done'
        print('GREEN abort_event', _receipt(task, result))
    finally:
        mp.undo()


def negative_owner_principal_tamper():
    """Expected red: a receipt approved for owner 1 is used after both
    owner fields are manually changed to owner 2. Unsupported tamper, not an
    online claim; return 1 with the observed receipt so the negative stays red.
    """
    mp, task, fake = _task(confirm=True)
    try:
        _approve(task)
        task['_userId'] = 2
        task['_principalContext'] = PrincipalContext.user(
            subject_id='user:2', owner_user_id=2).to_payload()
        result = callback_then_pipeline(task, fake)
        print('NEGATIVE_CONTROL_OBSERVED', _receipt(task, result))
        if result['before']:
            print('NEGATIVE_CONTROL_RED (expected, unsupported owner+principal tamper)')
            return 1
        print('NEGATIVE_CONTROL_GREEN_UNEXPECTED (re-pin and re-read the candidate)')
        return 0
    finally:
        mp.undo()


def main(argv=None):
    _install_network_guard()
    parser = argparse.ArgumentParser()
    parser.add_argument('--negative-control', action='store_true')
    args = parser.parse_args(argv)
    if args.negative_control:
        return negative_owner_principal_tamper()
    green_real_approval()
    green_attended_denial()
    green_revoked_receipt()
    green_custom_write_classification()
    green_stop_after_prefetch()
    green_abort_event()
    print('GREEN_OK')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
