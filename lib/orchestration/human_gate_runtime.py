"""Runtime request boundary for orchestration human gates (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.human_gate_events import human_gate_request_event
from lib.orchestration.human_gate_request_identity import HumanGateRequestIdentity
from lib.orchestration.human_gate_runtime_ports import (
    ApprovalRequester,
    GuidanceRequester,
    HumanGateRequestPorts,
)
from lib.orchestration.human_gate_runtime_result import HumanGateRuntimeResult

logger = get_logger(__name__)


class OrchestrationHumanGateRuntime:
    """Execute notify/approve/input gates behind explicit request ports."""

    def __init__(
        self, *, emit: Callable[[dict], None], abort_check: Callable[[], bool],
        ports: HumanGateRequestPorts | None = None, request_scope: str = '',
        identity: HumanGateRequestIdentity | None = None, owner_user_id: int | None = None,
    ) -> None:
        self._emit, self._abort_check = emit, abort_check
        self._ports = ports or HumanGateRequestPorts()
        self.identity = identity or HumanGateRequestIdentity(request_scope)
        self._owner_user_id = owner_user_id

    def _require_owner_user_id(self) -> int:
        from lib.identity import require_user_id
        return require_user_id(self._owner_user_id, context='orchestration human gate owner')

    def execute(self, node: dict, context: str) -> HumanGateRuntimeResult:
        prep = _rust_call('engine.human_gate_prepare', {'node': node})
        node_id, label, mode, prompt = prep['node_id'], prep['label'], prep['mode'], prep['prompt']
        if mode == 'notify':
            self._emit(prep['notify_event'])
            return HumanGateRuntimeResult(context=context)

        request_id = self.identity.next(node_id)

        def publish_request():
            self._emit(human_gate_request_event(
                node_id=node_id, name=label, mode=mode, prompt=prompt, request_id=request_id,
            ))

        if mode == 'input':
            answer = self._ports.request_guidance(
                request_id, _AbortAwareTask(self._abort_check, request_id),
                self._require_owner_user_id(), publish_request,
            )
            res = _rust_call('engine.human_gate_resolve', {
                'node_id': node_id, 'label': label, 'mode': mode, 'request_id': request_id,
                'context': context, 'cancelled': bool(self._abort_check()),
                'answer': None if answer is None else str(answer), 'approved': False,
            })
        else:
            approved = self._ports.request_approval(
                request_id, prep['timeout_sec'], self._require_owner_user_id(),
                _AbortAwareTask(self._abort_check, request_id), publish_request,
            )
            res = _rust_call('engine.human_gate_resolve', {
                'node_id': node_id, 'label': label, 'mode': mode, 'request_id': request_id,
                'context': context, 'cancelled': bool(self._abort_check()),
                'answer': None, 'approved': bool(approved),
            })
        self._emit(res['resolved_event'])
        return HumanGateRuntimeResult(context=res['context'], aborted=bool(res['aborted']))


class _AbortAwareTask:
    def __init__(self, abort_check: Callable[[], bool], request_id: str):
        self._abort_check, self._request_id = abort_check, request_id

    def get(self, key, default=None):
        if key == 'aborted':
            return bool(self._abort_check())
        return self._request_id if key == 'id' else default


__all__ = [
    'ApprovalRequester', 'GuidanceRequester', 'HumanGateRequestPorts',
    'HumanGateRequestIdentity', 'HumanGateRuntimeResult', 'OrchestrationHumanGateRuntime',
]
