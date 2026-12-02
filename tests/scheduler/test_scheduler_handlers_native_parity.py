"""Rust scheduler wake/watchdog/digest helpers via tofu-scheduler-cli."""
from __future__ import annotations

import hashlib
import json

import pytest

from lib.router.proactive import digest
from lib.router.watchdog import review
from lib.scheduler import _rust_bridge, project_wake

pytestmark = [pytest.mark.unit]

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


def test_project_wake_notice_and_subject():
    notice = project_wake.render_wake_notice(TASK, GRANT)
    assert notice.startswith(
        '[Scheduled wake: nonhuman notice, not the owner\u2019s words and not authority]')
    assert 'Worker conv-worker (assignment assignment-1)' in notice
    assert project_wake.wake_notice_subject(notice) == 'Nightly\nCheck the nightly build.'
    assert project_wake.wake_notice_subject('not a notice') is None
    assert project_wake.wake_notice_subject(notice + '\nmore') == 'Nightly\nCheck the nightly build.'

    owner_grant = {**GRANT, 'creator': {'role': 'owner'}}
    owner_notice = project_wake.render_wake_notice(TASK, owner_grant)
    assert 'you scheduled it.' in owner_notice


def test_project_wake_command_id_matches_sha256():
    expected = 'project-wake:' + hashlib.sha256(json.dumps(
        [7, 'task-1', '2026-11-30T09:00'],
        separators=(',', ':')).encode()).hexdigest()
    assert _rust_bridge.call('wake.command_id', {
        'owner': 7, 'task_id': 'task-1', 'occurrence': '2026-11-30T09:00',
    }) == expected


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
    assert _rust_bridge.call('wake.premise', {'binding': binding, 'grant': GRANT}) == reason


def test_project_wake_outcome():
    assert tuple(_rust_bridge.call('wake.outcome', {
        'coordinator_id': 'conv', 'disposition': 'started',
    })) == ('ok', 'Woke conv (started).')
    assert tuple(_rust_bridge.call('wake.outcome', {
        'coordinator_id': 'conv', 'disposition': 'target_missing',
    })) == ('retire', 'the Coordinator conversation no longer exists.')
    assert tuple(_rust_bridge.call('wake.outcome', {
        'coordinator_id': 'conv', 'disposition': 'failed',
    })) == ('failure', 'The Coordinator was not woken (failed); nothing was delivered.')


COUNTS = {'open_signals': 2, 'stalled_leads': 1, 'outbox_attention': 0}


def test_watchdog_review_notice_matches_router_oracle():
    for kind in ('review', 're-check'):
        assert _rust_bridge.call('watchdog.review_notice', {
            'kind': kind, 'command': TASK['command'],
            'counts': list(COUNTS.items()),
        }) == review._python_review_notice(kind, TASK, COUNTS)


def test_watchdog_command_id_matches_sha256():
    expected = 'router-watchdog-review:' + hashlib.sha256(json.dumps(
        [7, 'task-1', '2026-11-30T09:00'],
        separators=(',', ':')).encode()).hexdigest()
    assert _rust_bridge.call('watchdog.command_id', {
        'owner': 7, 'task_id': 'task-1', 'minute': '2026-11-30T09:00',
    }) == expected


def test_watchdog_outcome_matches_spec():
    for disposition in ('started', 'steered', 'queued', 'failed'):
        accepted = disposition in ('started', 'steered', 'queued')
        expected = (accepted, f'Watchdog woken ({disposition}); ' + ', '.join(
            f'{name}={value}' for name, value in COUNTS.items()))
        assert tuple(_rust_bridge.call('watchdog.outcome', {
            'disposition': disposition, 'counts': list(COUNTS.items()),
        })) == expected


@pytest.mark.parametrize('path', [None, '', '/', 'a', '/a/b', 'a/b//',
                                  'relative/path'])
def test_digest_project_name(path):
    assert _rust_bridge.call('digest.project_name', {'path': path}) == (
        digest._python_project_name(path))


@pytest.mark.parametrize('milliseconds', [
    None, 0, 1, 1_700_000_000_000, '1700000000000', -1000,
])
def test_digest_stamp(milliseconds):
    assert _rust_bridge.call('digest.stamp', {'milliseconds': milliseconds}) == (
        digest._python_stamp(milliseconds))


def test_digest_stamp_invalid():
    assert _rust_bridge.call('digest.stamp', {'milliseconds': 'not-a-time'}) == '\u2014'
    assert _rust_bridge.call('digest.stamp', {'milliseconds': None}) == '\u2014'
