"""Native scheduler handler bodies match the Python owner oracles."""
from __future__ import annotations

import hashlib
import json
from datetime import datetime

import pytest

from lib.router.proactive import digest
from lib.router.watchdog import review
from lib.scheduler import manager, project_wake

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]

GRANT = {
    'projectPath': '/work/project',
    'coordinatorId': 'conv-coordinator',
    'reason': 'Check the nightly build.',
    'bindingRevision': 4,
    'creator': {
        'role': 'worker',
        'conversationId': 'conv-worker',
        'assignmentId': 'assignment-1',
    },
}
TASK = {'id': 'task-1', 'name': 'Nightly', 'schedule': '0 9 * * *',
        'user_id': 7, 'command': 'wake'}


def test_project_wake_notice_matches_oracle():
    assert manager._native.project_wake_notice(TASK, GRANT) == (
        project_wake._python_render_wake_notice(TASK, GRANT))
    owner_grant = {**GRANT, 'creator': {'role': 'owner'}}
    assert manager._native.project_wake_notice(TASK, owner_grant) == (
        project_wake._python_render_wake_notice(TASK, owner_grant))


def test_wake_notice_subject_matches_oracle():
    notice = project_wake._python_render_wake_notice(TASK, GRANT)
    assert manager._native.wake_notice_subject(notice) == (
        project_wake._python_wake_notice_subject(notice))
    assert manager._native.wake_notice_subject('not a notice') is None
    assert project_wake._python_wake_notice_subject('not a notice') is None
    assert manager._native.wake_notice_subject(notice + '\nmore') == (
        project_wake._python_wake_notice_subject(notice + '\nmore'))


def test_project_wake_command_id_matches_python():
    expected = 'project-wake:' + hashlib.sha256(json.dumps(
        [7, 'task-1', '2026-11-30T09:00'],
        separators=(',', ':')).encode()).hexdigest()
    assert manager._native.project_wake_command_id(
        7, 'task-1', '2026-11-30T09:00') == expected


@pytest.mark.parametrize('binding,reason', [
    ({'availability': 'available', 'conversationId': 'conv-coordinator',
      'revision': 4}, None),
    ({'availability': 'missing', 'conversationId': 'conv-coordinator',
      'revision': 4}, 'the project\u2019s Coordinator binding changed since it was scheduled.'),
    ({'availability': 'available', 'conversationId': 'other',
      'revision': 4}, 'the project\u2019s Coordinator binding changed since it was scheduled.'),
    ({'availability': 'available', 'conversationId': 'conv-coordinator',
      'revision': 3}, 'the project\u2019s Coordinator binding changed since it was scheduled.'),
])
def test_project_wake_premise(binding, reason):
    assert manager._native.project_wake_premise(binding, GRANT) == reason


def test_project_wake_outcome():
    assert manager._native.project_wake_outcome(
        'conv', 'started') == ('ok', 'Woke conv (started).')
    assert manager._native.project_wake_outcome(
        'conv', 'target_missing') == (
            'retire', 'the Coordinator conversation no longer exists.')
    assert manager._native.project_wake_outcome(
        'conv', 'failed') == (
            'failure',
            'The Coordinator was not woken (failed); nothing was delivered.')


COUNTS = {'open_signals': 2, 'stalled_leads': 1, 'outbox_attention': 0}


def test_watchdog_review_notice_matches_oracle():
    for kind in ('review', 're-check'):
        assert manager._native.watchdog_review_notice(
            kind, TASK, COUNTS) == review._python_review_notice(
                kind, TASK, COUNTS)


def test_watchdog_command_id_matches_python():
    expected = 'router-watchdog-review:' + hashlib.sha256(json.dumps(
        [7, 'task-1', '2026-11-30T09:00'],
        separators=(',', ':')).encode()).hexdigest()
    assert manager._native.watchdog_review_command_id(
        7, 'task-1', '2026-11-30T09:00') == expected


def test_watchdog_outcome_matches_python():
    for disposition in ('started', 'steered', 'queued', 'failed'):
        accepted = disposition in ('started', 'steered', 'queued')
        expected = (accepted, f'Watchdog woken ({disposition}); ' + ', '.join(
            f'{name}={value}' for name, value in COUNTS.items()))
        assert manager._native.watchdog_review_outcome(
            disposition, COUNTS) == expected


@pytest.mark.parametrize('path', [None, '', '/', 'a', '/a/b', 'a/b//',
                                  'relative/path'])
def test_digest_project_name(path):
    assert manager._native.digest_project_name(path) == (
        digest._python_project_name(path))


@pytest.mark.parametrize('milliseconds', [
    None, 0, 1, 1_700_000_000_000, '1700000000000', -1000,
])
def test_digest_stamp(milliseconds):
    assert manager._native.digest_stamp(milliseconds) == (
        digest._python_stamp(milliseconds))


def test_digest_stamp_invalid():
    assert manager._native.digest_stamp('not-a-time') == '\u2014'
    assert manager._native.digest_stamp(object()) == '\u2014'
