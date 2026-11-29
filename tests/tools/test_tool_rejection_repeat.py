"""A refused call that is re-sent unchanged must be named as a repeat.

The incident shape this covers: a real tool, the same arguments, the same
contract refusal, repeated across rounds with other work in between. The
exact-round guard cannot see it (the surrounding calls differ) and the
hallucination breaker only counts invented names, so nothing told the model
that its resend could not succeed.
"""
from __future__ import annotations

import json
import os
import sys

import pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))

from lib.tool_input_repair import (  # noqa: E402
    ingest_tool_call,
    report_repeated_rejection,
)
from lib.tools.contracts import adapt_legacy_tool_contract  # noqa: E402
from lib.tools.todo import TODO_WRITE_TOOL  # noqa: E402

pytestmark = pytest.mark.unit


def _contract_docs():
    return {'todo_write': adapt_legacy_tool_contract(
        TODO_WRITE_TOOL).search_document()}


def _ingest(conv_id, args_dict, *, emit_audit=False):
    return ingest_tool_call(
        {'id': 'tc1', 'function': {
            'name': 'todo_write', 'arguments': json.dumps(args_dict)}},
        conv_id=conv_id, emit_audit=emit_audit,
        contract_documents_by_name=_contract_docs())


def _too_long(content='x' * 513):
    return {'todos': [{'content': content, 'status': 'pending'}]}


def test_identical_resend_is_named_as_a_repeat():
    conv = 'test-repeat-named'
    first = _ingest(conv, _too_long())
    second = _ingest(conv, _too_long())

    assert first.parse_error is not None
    assert 'already refused for the same reason' not in first.parse_error
    assert second.parse_error.startswith(first.parse_error)
    assert 'already refused for the same reason' in second.parse_error
    assert '[invalid_argument_length]' in second.parse_error
    # The refusal is still the refusal: not softened into a success.
    assert 'was NOT executed' in second.parse_error


def test_every_later_repeat_keeps_byte_identical_text():
    """A per-occurrence count would change the model-visible result every
    round and silently retire the exact-round repetition stop."""
    conv = 'test-repeat-stable-text'
    _ingest(conv, _too_long())
    second = _ingest(conv, _too_long())
    third = _ingest(conv, _too_long())
    assert third.parse_error == second.parse_error


def test_different_arguments_are_not_a_repetition():
    conv = 'test-repeat-different-args'
    _ingest(conv, _too_long('x' * 513))
    other = _ingest(conv, _too_long('y' * 514))
    assert 'already refused for the same reason' not in other.parse_error


def test_argument_key_order_does_not_hide_a_repetition():
    conv = 'test-repeat-key-order'
    _ingest(conv, {'todos': [{'content': 'x' * 513, 'status': 'pending'}],
                   'reason': 'plan'})
    reordered = _ingest(conv, {'reason': 'plan',
                               'todos': [{'status': 'pending',
                                          'content': 'x' * 513}]})
    assert 'already refused for the same reason' in reordered.parse_error


def test_one_diagnosis_event_names_the_disposition(monkeypatch):
    events = []
    monkeypatch.setattr('lib.tool_input_repair._rejection.audit_log',
                        lambda event, **details: events.append((event, details)))
    conv = 'test-repeat-audit'
    _ingest(conv, _too_long(), emit_audit=True)
    assert [e for e, _ in events if e == 'tool_rejection_repeated'] == []
    _ingest(conv, _too_long(), emit_audit=True)
    repeats = [details for event, details in events
               if event == 'tool_rejection_repeated']
    assert len(repeats) == 1
    assert repeats[0]['tool'] == 'todo_write'
    assert repeats[0]['code'] == 'invalid_argument_length'
    # A correction was named, so the model ignored it; not a contract gap.
    assert repeats[0]['diagnosis'] == 'model_ignored_correction'
    assert len(repeats[0]['args_sha256']) == 64
    # A third refusal is not a second new pattern.
    _ingest(conv, _too_long(), emit_audit=True)
    assert len([1 for event, _ in events
                if event == 'tool_rejection_repeated']) == 1


def test_contract_without_a_named_correction_is_a_design_gap(monkeypatch):
    events = []
    monkeypatch.setattr('lib.tool_input_repair._rejection.audit_log',
                        lambda event, **details: events.append((event, details)))
    report_repeated_rejection(
        'some_tool', 'invalid_argument_value', path='$.x', digest='0' * 64,
        has_correction=False, conv_id='test-repeat-gap')
    assert events[0][1]['diagnosis'] == 'contract_gap'


def test_a_successful_call_never_carries_a_repeat_notice():
    conv = 'test-repeat-success'
    result = _ingest(conv, {'todos': [
        {'id': 'a', 'content': 'one', 'status': 'pending'}]})
    assert result.parse_error is None
    assert result.contract_error is None
