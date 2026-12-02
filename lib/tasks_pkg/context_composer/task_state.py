"""Versioned task-state projection derived from transcript and tool events (Rust-backed)."""

from __future__ import annotations

import json
from dataclasses import asdict, dataclass
from typing import Any

from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class TaskStateSnapshotV1:
    """Bounded state rebuilt from one task's current observable events."""

    contract_version: str = "tofu.task-state/v1"
    goal: str = ""
    hard_constraints: tuple[str, ...] = ()
    decisions: tuple[str, ...] = ()
    completed_work: tuple[str, ...] = ()
    files: tuple[str, ...] = ()
    tests: tuple[str, ...] = ()
    errors: tuple[str, ...] = ()
    open_questions: tuple[str, ...] = ()
    todos: tuple[str, ...] = ()
    evidence_refs: tuple[str, ...] = ()
    next_steps: tuple[str, ...] = ()
    observed_at_ms: int = 0
    world_version: str = ""
    source_digest: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def to_context_text(self) -> str:
        return json.dumps(self.to_dict(), ensure_ascii=False,
                          sort_keys=True, separators=(",", ":"))


def derive_task_state_snapshot(messages: list[dict[str, Any]],
                               task: dict[str, Any] | None = None
                               ) -> TaskStateSnapshotV1:
    """Derive state without treating unverified assistant text as completion."""
    task_dict = task if isinstance(task, dict) else {}
    from lib.tasks_pkg.message_semantics import is_request_message
    flags = [bool(is_request_message(m)) for m in messages]
    data = _rust_call('context.derive_task_state_snapshot', {
        'messages': messages,
        'task': {
            '_hardConstraints': list(task_dict.get('_hardConstraints') or ()),
            '_decisions': list(task_dict.get('_decisions') or ()),
            '_tests': list(task_dict.get('_tests') or ()),
            '_openQuestions': list(task_dict.get('_openQuestions') or ()),
            '_todos': list(task_dict.get('_todos') or ()),
            '_nextSteps': list(task_dict.get('_nextSteps') or ()),
            '_observedAtMs': task_dict.get('_observedAtMs'),
            '_worldVersion': task_dict.get('_worldVersion'),
            'toolRounds': task_dict.get('toolRounds'),
        },
        'request_message_flags': flags,
    })
    return TaskStateSnapshotV1(
        contract_version=str(data['contract_version']),
        goal=str(data['goal']),
        hard_constraints=tuple(data['hard_constraints']),
        decisions=tuple(data['decisions']),
        completed_work=tuple(data['completed_work']),
        files=tuple(data['files']),
        tests=tuple(data['tests']),
        errors=tuple(data['errors']),
        open_questions=tuple(data['open_questions']),
        todos=tuple(data['todos']),
        evidence_refs=tuple(data['evidence_refs']),
        next_steps=tuple(data['next_steps']),
        observed_at_ms=int(data['observed_at_ms']),
        world_version=str(data['world_version']),
        source_digest=str(data['source_digest']),
    )


__all__ = ["TaskStateSnapshotV1", "derive_task_state_snapshot"]
