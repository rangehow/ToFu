"""Incremental and final persistence port for Flow-backed chat turns."""

from __future__ import annotations

from collections.abc import Callable
from copy import deepcopy

from lib.log import get_logger

logger = get_logger(__name__)
_FENCE_KEYS = ('convId', '_turnId', '_attemptId', '_userId', '_flowSyncedCount', '_flowLiveTurn')


class OrchestrationChatTurnPersistence:
    """Persist an adapter-owned live turn buffer through shared chat ports."""

    def __init__(
        self, task: dict, *, store_turns: Callable[[dict, list[dict]], None],
        sync_turns: Callable[[dict, list[dict]], int | None], retry_commit: Callable | None = None,
    ):
        self._task, self._store_turns, self._sync_turns = task, store_turns, sync_turns
        self._retry_commit = retry_commit
        self._messages: list[dict] | None = None
        self._pending_commit: tuple[dict, list[dict]] | None = None

    def bind(self, messages: list[dict]) -> None:
        if not isinstance(messages, list):
            raise TypeError('chat turn buffer must be a list')
        if self._messages is not None and self._messages is not messages:
            raise RuntimeError('chat turn persistence is already bound')
        self._messages = messages

    def messages(self) -> list[dict]:
        return self._messages if self._messages is not None else []

    def _persist(self, turns: list[dict]) -> None:
        from lib.conversation_sync.attempt_identity import is_conversation_attempt
        from lib.orchestration.graph import FlowEventDeliveryError

        self._store_turns(self._task, turns)
        fence = {k: deepcopy(self._task.get(k)) for k in _FENCE_KEYS}
        durable = is_conversation_attempt(self._task)
        synced_count = int(self._task.get('_flowSyncedCount') or 0) if durable else 0
        pending_turns = turns[max(0, min(synced_count, len(turns) - 1)):]
        if self._pending_commit != (fence, pending_turns) and durable and synced_count < len(turns):
            from lib.turn_lifecycle import record_task_event
            if not record_task_event(self._task, {}):
                raise FlowEventDeliveryError('Flow output checkpoint lost Turn authority')
        self._pending_commit = ({k: deepcopy(self._task.get(k)) for k in _FENCE_KEYS}, deepcopy(pending_turns))
        self._sync_turns(self._task, turns)
        if is_conversation_attempt(self._task) and int(self._task.get('_flowSyncedCount') or 0) != len(turns):
            raise FlowEventDeliveryError('Flow output commit was not acknowledged')
        self._pending_commit = None

    def _persistence_failed(self, exc: Exception) -> None:
        from lib.conversation_sync.attempt_identity import is_conversation_attempt
        if not is_conversation_attempt(self._task):
            return
        from lib.orchestration.graph import FlowEventDeliveryError
        abort = self._task.get('abort_event')
        if abort is not None:
            abort.set()
        raise FlowEventDeliveryError(f'Could not commit Flow output: {exc}') from exc

    def _persist_with_transient_retry(self, turns: list[dict]) -> None:
        if self._retry_commit is None:
            self._persist(turns)
            return
        self._retry_commit(
            lambda: self._persist(turns), abort_event=self._task.get('abort_event'),
            label=f'flow chat turn commit task={str(self._task.get("id") or "")}',
        )

    def __call__(self, _message: dict) -> bool:
        turns = self.messages()
        if not turns:
            return False
        try:
            self._persist_with_transient_retry(turns)
        except Exception as exc:
            self._persistence_failed(exc)
            logger.warning('[FlowChat] per-turn DB sync failed (non-fatal) task=%s: %s', str(self._task.get('id') or ''), exc)
            return False
        try:
            from lib.translate.terminal import schedule_settled_visible_turn_translations
            schedule_settled_visible_turn_translations(self._task)
        except Exception as exc:
            logger.debug('[FlowChat] settled-turn translate schedule failed (non-fatal) task=%s: %s', str(self._task.get('id') or ''), exc)
        return True

    def finalize(self) -> bool:
        turns = self.messages()
        if not turns:
            return False
        try:
            self._persist_with_transient_retry(turns)
            return True
        except Exception as exc:
            self._persistence_failed(exc)
            logger.warning('[FlowChat] final DB sync failed (non-fatal) task=%s: %s', str(self._task.get('id') or ''), exc)
            return False


__all__ = ['OrchestrationChatTurnPersistence']
