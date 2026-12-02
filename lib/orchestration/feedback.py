"""Shared-context feedback and convergence state for orchestration loops (Rust-backed)."""

from __future__ import annotations

import threading
from collections.abc import Callable
from typing import Any

from lib.agent_verdict import (
    AUTOPILOT_STUCK_WINDOW,
    autopilot_progress_window,
    detect_diminishing_returns,
    detect_stuck,
    parse_progress,
)
from lib.orchestration._rust_bridge import call as _rust_call

CARRY_ATTEMPT_CHARS = 1800
CARRY_FEEDBACK_CHARS = 1800
STUCK_JACCARD = 0.60


class OrchestrationFeedbackState:
    """Thread-safe feedback channel and per-loop convergence ledger."""

    def __init__(
        self,
        *,
        lock: Any | None = None,
        attempt_chars: int = CARRY_ATTEMPT_CHARS,
        feedback_chars: int = CARRY_FEEDBACK_CHARS,
    ):
        self._lock = lock or threading.Lock()
        self._attempt_chars = max(1, int(attempt_chars))
        self._feedback_chars = max(1, int(feedback_chars))
        self._node_memory: dict[str, str] = {}
        self._pending_feedback = ''
        self._pending_directive = ''
        self._history: list[str] = []
        self._vu_progress: list[dict] = []
        self._verifier_tool_rounds = 0

    def reset_loop(self) -> None:
        with self._lock:
            self._pending_feedback = ''
            self._pending_directive = ''
            self._history = []
            self._vu_progress = []
            self._verifier_tool_rounds = 0

    def compose_shared_context(
        self, node_id: str, upstream: str, *, include_history: bool = True,
    ) -> str:
        with self._lock:
            prior = self._node_memory.get(node_id, '')
            feedback = self._pending_feedback
            directive = self._pending_directive
        return _rust_call('runtime.compose_shared_context', {
            'upstream': upstream or '',
            'prior': prior,
            'feedback': feedback,
            'directive': directive,
            'include_history': bool(include_history),
            'attempt_chars': self._attempt_chars,
            'feedback_chars': self._feedback_chars,
        })

    def complete_role(
        self, node_id: str, output: str, *, shared: bool, verifier: bool,
    ) -> None:
        with self._lock:
            if shared:
                self._node_memory[node_id] = output
                self._pending_feedback = ''
                self._pending_directive = ''
            if verifier:
                self._pending_feedback = output

    def record_verifier_tool_rounds(self, count: int) -> None:
        with self._lock:
            self._verifier_tool_rounds += max(0, int(count or 0))

    def verifier_tool_rounds(self) -> int:
        with self._lock:
            return self._verifier_tool_rounds

    def set_directive(self, directive: str) -> None:
        with self._lock:
            self._pending_directive = directive or ''

    def append_verifier_feedback(self, output: str) -> None:
        with self._lock:
            self._history.append(output or '')

    def record_virtual_user_progress(
        self,
        verifier_output: str,
        producer_snapshot: dict,
        *,
        progress_parser: Callable[[str], tuple] = parse_progress,
    ) -> dict:
        resolved, _remaining = progress_parser(verifier_output or '')
        with self._lock:
            entry = _rust_call('runtime.compute_vu_progress_entry', {
                'resolved': resolved,
                'previous_history': self._vu_progress,
                'producer_snapshot': producer_snapshot or {},
            })
            self._vu_progress.append(entry)
            return dict(entry)

    def append_native_progress(self, entry: dict) -> None:
        with self._lock:
            self._vu_progress.append({**entry, 'targets': list(entry['targets'])})

    def detects_stuck(self, *, verifier_role: str = '') -> bool:
        window = AUTOPILOT_STUCK_WINDOW if verifier_role == 'virtual_user' else 2
        with self._lock:
            history = list(self._history)
        return detect_stuck(history, threshold=STUCK_JACCARD, window=window)

    def no_progress_window(self) -> int:
        window = autopilot_progress_window()
        if not window:
            return 0
        with self._lock:
            progress = [dict(entry) for entry in self._vu_progress]
        return window if detect_diminishing_returns(progress, window=window) else 0

    def node_memory_snapshot(self) -> dict[str, str]:
        with self._lock:
            return dict(self._node_memory)

    def replace_node_memory(self, memory: dict[str, str]) -> None:
        with self._lock:
            self._node_memory = dict(memory or {})

    def pending_feedback(self) -> str:
        with self._lock:
            return self._pending_feedback

    def replace_pending_feedback(self, feedback: str) -> None:
        with self._lock:
            self._pending_feedback = feedback or ''

    def pending_directive(self) -> str:
        with self._lock:
            return self._pending_directive

    def replace_pending_directive(self, directive: str) -> None:
        self.set_directive(directive)

    def history_snapshot(self) -> list[str]:
        with self._lock:
            return list(self._history)

    def replace_history(self, history: list[str]) -> None:
        with self._lock:
            self._history = list(history or [])

    def vu_progress_snapshot(self) -> list[dict]:
        with self._lock:
            return [dict(entry) for entry in self._vu_progress]

    def replace_vu_progress(self, progress: list[dict]) -> None:
        with self._lock:
            self._vu_progress = [dict(entry) for entry in progress or []]

    def replace_verifier_tool_rounds(self, count: int) -> None:
        with self._lock:
            self._verifier_tool_rounds = max(0, int(count or 0))


__all__ = [
    'CARRY_ATTEMPT_CHARS', 'CARRY_FEEDBACK_CHARS', 'STUCK_JACCARD',
    'OrchestrationFeedbackState',
]
