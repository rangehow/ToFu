"""FlowExecutor -> chat UI bridge (Rust-backed state machine)."""

from __future__ import annotations

import time
import uuid
from collections.abc import Callable

from lib.orchestration._execution_projection import _PLANNER_ROLES
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.chat_flow_projection import (
    flow_emits_for_role,
)
from lib.orchestration.graph import FlowEventDeliveryError
from lib.orchestration.usage_accounting import FlowUsageLedger

_ = _PLANNER_ROLES  # referenced by architecture ownership checks


class FlowEventAdapter:
    """Translate FlowExecutor events into chat messages + live SSE via Rust."""

    _derive_emits = staticmethod(flow_emits_for_role)

    def __init__(
        self,
        emit: Callable | None = None,
        on_stream: Callable | None = None,
        *,
        vu_run_id: str = '',
        vu_flow: bool = False,
        projection: str = 'critic',
    ):
        self._emit = emit
        self._on_stream = on_stream
        self.messages: list[dict] = []
        self._usage_ledger = FlowUsageLedger()
        self._completed_invocations: dict[str, dict] = {}
        self._state: dict = {
            'vu_run_id': vu_run_id or '',
            'vu_flow': bool(vu_flow),
            'projection': (
                projection if projection in ('critic', 'autopilot', 'flow')
                else 'flow'
            ),
            'vu_msg_id': '',
            'iteration': 0,
            'planner_iteration': 0,
            'next_phase': 'worker',
            'pending_replan': False,
            'cur_role': '',
            'terminal_fingerprints': {},
        }

    def on_event(self, ev: dict):
        """Consume one FlowExecutor event; may produce messages + SSE events."""
        etype = ev.get('type') if isinstance(ev, dict) else None
        if not etype:
            return
        try:
            vu_stripped_out = None
            if etype == 'step_complete' and ev.get('role') == 'virtual_user':
                canonical = ev.get('outputProjection')
                raw_out = (
                    canonical.get('content') or ''
                    if isinstance(canonical, dict)
                    else ev.get('output')
                )
                if raw_out is None:
                    raw_out = ev.get('preview') or ''
                from lib.agent_verdict import strip_machine_tokens
                vu_stripped_out = strip_machine_tokens(str(raw_out))

            new_vu_msg_id = (
                uuid.uuid4().hex
                if etype in ('step_start', 'step_complete', 'zero_deliverable_guard')
                else ''
            )
            res = _rust_call('chat.adapter_on_event', {
                'state': self._state,
                'event': ev,
                'timestamp': _now(),
                'new_vu_msg_id': new_vu_msg_id,
                'vu_stripped_out': vu_stripped_out,
                'completed_ids': list(self._completed_invocations.keys()),
            })
            self._state = res['state']
            accounting = res.get('accounting')
            if isinstance(accounting, dict) and accounting:
                self._usage_ledger.record(accounting)
            for action in res.get('actions') or ():
                kind = action.get('kind')
                if kind == 'stream':
                    self._stream(action['event'])
                elif kind == 'push':
                    self._push(action['message'])
                elif kind == 'replay_emit':
                    message = self._completed_invocations.get(action['identity'])
                    if message is not None and self._emit:
                        self._deliver_emit(message)
        except FlowEventDeliveryError:
            raise
        except Exception as exc:
            raise FlowEventDeliveryError(
                f'Flow event {etype} failed: {exc}') from exc

    @property
    def usage_summary(self) -> dict:
        """Non-additive child snapshot; never substitute for phase-zero usage."""
        return self._usage_ledger.summary()

    def drain(self) -> list[dict]:
        """Return accumulated flow messages and clear the buffer."""
        out = self.messages
        self.messages = []
        return out

    def _deliver_emit(self, msg: dict) -> None:
        try:
            self._emit(msg)
        except FlowEventDeliveryError:
            raise
        except Exception as exc:
            raise FlowEventDeliveryError(
                f'Flow output persistence failed: {exc}') from exc

    def _push(self, msg: dict) -> None:
        self.messages.append(msg)
        identity = (msg.get('usageAccounting') or {}).get('invocationId')
        if identity:
            self._completed_invocations[identity] = msg
        if self._emit:
            self._deliver_emit(msg)

    def _stream(self, ev: dict) -> None:
        if self._on_stream:
            try:
                self._on_stream(ev)
            except FlowEventDeliveryError:
                raise
            except Exception as exc:
                raise FlowEventDeliveryError(
                    f'Flow output delivery failed: {exc}') from exc


def _now() -> str:
    return time.strftime('%Y-%m-%dT%H:%M:%S')


__all__ = ['FlowEventAdapter']
