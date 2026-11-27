"""Background run_command keeps task scratch until its own process exits.

A parent task's Stop or settlement is not proof that an explicit background
command stopped. These use task-owned synthetic processes and a fake command
record root; no shared cache or business data is touched.
"""
from __future__ import annotations

import re
import shutil
import time
from pathlib import Path
from unittest.mock import Mock

import pytest

from lib import integration_control as ic
from lib.project_mod import delivery, task_spares
from lib.tasks_pkg import background_commands
from lib.tasks_pkg.handlers import project
from tests.storage.test_local_task_checkouts import OWNER, create, layout as layout

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def clean_background_registry():
    with background_commands._lock:
        background_commands._registry.clear()
    yield
    for command_id in list(background_commands._registry):
        try:
            background_commands.kill_background_command(command_id, user_id=OWNER)
        except Exception:
            pass
        try:
            background_commands.check_background_command(
                command_id, user_id=OWNER, wait_s=10)
        except Exception:
            pass
    with background_commands._lock:
        background_commands._registry.clear()


def _wait_for(predicate, *, timeout=20.0, interval=0.05):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(interval)
    raise AssertionError('condition did not become true')


def _command_id(result):
    text = result[1] if isinstance(result, tuple) else str(result)
    match = re.search(r'\[Command moved to background: (bg_[0-9a-f]{12})', text)
    assert match, text
    return match.group(1)


def _start_background(layout, monkeypatch, task_id):
    checkout = create(layout, task_id)
    scratch = Path(task_spares.checkout_scratch(checkout))
    monkeypatch.setattr(background_commands, '_records_root',
                        lambda: str(layout['tmp'] / 'records'))
    monkeypatch.setattr(project, '_finalize_tool_round', Mock())
    task = {'id': task_id, 'convId': '', '_userId': OWNER, 'status': 'running',
            'config': {'projectPath': str(checkout)}}
    command = 'printf started > "$TMPDIR/background-marker"; sleep 30'
    result = project._handle_project_tool(
        task, {}, 'run_command', 'tc-bg', {'command': command, 'background': True}, 1,
        {'toolName': 'run_command', 'toolCallId': 'tc-bg'}, {}, str(checkout), True)
    command_id = _command_id(result)
    _wait_for(lambda: (scratch / 'background-marker').is_file(), timeout=10)
    return checkout, scratch, command_id, task


def _stop(command_id):
    assert background_commands.kill_background_command(command_id, user_id=OWNER)
    snapshot = background_commands.check_background_command(
        command_id, user_id=OWNER, wait_s=20)
    assert snapshot is not None and snapshot['status'] == 'completed', snapshot


def test_discard_keeps_a_running_background_commands_checkout_and_scratch(
        layout, monkeypatch):
    checkout, scratch, command_id, task = _start_background(layout, monkeypatch, 'bg-discard')
    assert background_commands.task_has_running_commands(
        task_id='bg-discard', user_id=OWNER)
    # Stopping/settling the parent cannot be used as proof that an explicit
    # background command stopped; its own process still owns the marker.
    task.update(status='stopped', aborted=True)
    time.sleep(0.1)
    assert background_commands.check_background_command(
        command_id, user_id=OWNER)['status'] == 'running'
    assert (scratch / 'background-marker').is_file()

    receipt = ic.discard_workspace(str(layout['root']), 'bg-discard', user_id=OWNER)
    assert receipt['state'] == 'discarded'
    assert checkout.is_dir(), 'discard retired a checkout a live command still owns'
    assert scratch.is_dir(), 'discard removed a live command task scratch'

    _stop(command_id)
    assert not background_commands.task_has_running_commands(
        task_id='bg-discard', user_id=OWNER)
    retired = ic.retire_discarded_checkout(
        str(layout['root']), 'bg-discard', user_id=OWNER)
    assert retired == 'removed', retired
    assert not checkout.exists() and not scratch.exists()


def test_settlement_is_blocked_and_scratch_survives_until_background_exits(
        layout, monkeypatch):
    checkout, scratch, command_id, _ = _start_background(layout, monkeypatch, 'bg-settle')
    delivery.bind_task_workspace(str(layout['root']), 'bg-settle', user_id=OWNER,
                                 conversation_id='')
    receipt = delivery.settle_task_workspace(
        str(layout['root']), 'bg-settle', user_id=OWNER, outcome='completed')
    assert receipt['state'] == 'blocked', receipt
    assert receipt['reason'] == 'task_background_commands_running', receipt
    assert checkout.is_dir() and scratch.is_dir()

    _stop(command_id)
    # The next pass owns reclamation; settlement itself must not use the
    # parent's exit as proof that the detached command stopped.
    assert not background_commands.task_has_running_commands(
        task_id='bg-settle', user_id=OWNER)
    after = delivery.settle_task_workspace(
        str(layout['root']), 'bg-settle', user_id=OWNER, outcome='completed')
    assert after['state'] != 'blocked' or after.get('reason') != 'task_background_commands_running', after


def test_retire_scratch_defers_itself_until_the_background_process_exits(
        layout, monkeypatch):
    checkout, scratch, command_id, _ = _start_background(layout, monkeypatch, 'bg-retire')
    shutil.rmtree(checkout)
    task_spares.retire_scratch(checkout, task_id='bg-retire', user_id=OWNER)
    assert scratch.is_dir(), 'scratch was removed while its command still ran'
    _stop(command_id)
    task_spares.retire_scratch(checkout, task_id='bg-retire', user_id=OWNER)
    assert not scratch.exists()


def test_a_finished_sibling_does_not_reclaim_another_background_commands_scratch(
        layout, monkeypatch):
    checkout, scratch, first, _ = _start_background(layout, monkeypatch, 'bg-siblings')
    # A second command of the same task uses the same task scratch. The first
    # completing must not make the checkout/scratch look reclaimable.
    task = {'id': 'bg-siblings', 'convId': '', '_userId': OWNER, 'status': 'running',
            'config': {'projectPath': str(checkout)}}
    result = project._handle_project_tool(
        task, {}, 'run_command', 'tc-bg-2',
        {'command': 'printf sibling > "$TMPDIR/sibling-marker"; sleep 30', 'background': True},
        1, {'toolName': 'run_command', 'toolCallId': 'tc-bg-2'}, {}, str(checkout), True)
    second = _command_id(result)
    _wait_for(lambda: (scratch / 'sibling-marker').is_file(), timeout=10)
    _stop(first)
    assert scratch.is_dir() and checkout.is_dir()
    assert background_commands.task_has_running_commands(
        task_id='bg-siblings', user_id=OWNER)
    _stop(second)
    shutil.rmtree(checkout, ignore_errors=True)
    task_spares.retire_scratch(checkout)
    assert not scratch.exists()
