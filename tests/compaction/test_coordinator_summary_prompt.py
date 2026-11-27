"""A Coordinator's summary is a state receipt, not a coding transcript digest."""

import pytest

from lib.tasks_pkg.compaction._layer2._prompt import (
    _SUMMARY_SYSTEM_PROMPT, summary_system_prompt,
)

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('task', [None, {}, {'config': {'model': 'gpt-6.1-terra'}}])
def test_ordinary_summary_prompt_is_unchanged(task):
    assert summary_system_prompt(task) == _SUMMARY_SYSTEM_PROMPT


@pytest.mark.parametrize('task', [
    {'_coordinatorDispatchScope': {'project_path': '/project'}},
    {'config': {'_coordinatorProvision': 'provision'}},
])
def test_coordinator_summary_preserves_board_questions_and_worker_state(task):
    prompt = summary_system_prompt(task)
    assert prompt.startswith(_SUMMARY_SYSTEM_PROMPT)
    assert 'Coordinator state (dispatch-only role)' in prompt
    assert 'task-board' in prompt
    assert "owner's unanswered questions" in prompt
    assert 'Worker state that still needs the Coordinator' in prompt
    assert 'Drop old tool receipts' in prompt
    assert 'Never' in prompt and 'invent a Worker result' in prompt
