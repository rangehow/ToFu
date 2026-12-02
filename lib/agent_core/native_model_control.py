"""Counted native model callbacks over the existing owned stdio process.

Entry: ModelRequest, ModelSettlement, ModelPolicy; internal ModelControl joins
callbacks and cleanup. Protocol transitions and validation execute in pure-Rust.
"""
import asyncio
from collections.abc import Mapping as Mapping
from dataclasses import dataclass, field, replace
import json
import threading
import time
from typing import Any, Protocol

from lib.agent_core import _rust_bridge
from lib.agent_core.native_process import NativeProcessError, _encode_reply, _joined
from lib.identity import PrincipalContext


@dataclass(frozen=True, slots=True)
class ModelRequest:
    principal: PrincipalContext
    task_id: str
    attempt_ordinal: int
    input_tokens: int
    max_output_tokens: int
    minimum_output_tokens: int
    cancelled: threading.Event


@dataclass(frozen=True, slots=True)
class ModelSettlement:
    request: ModelRequest
    usage_json: bytes | None
    unsent: bool

    @property
    def usage(self):
        return None if self.usage_json is None else json.loads(self.usage_json)


@dataclass(frozen=True, slots=True)
class ModelDispatch:
    """One complete host-prepared header set; repr never reveals credentials."""

    headers_json: bytes = field(repr=False)

    @staticmethod
    def _validate(values):
        if not isinstance(values, dict):
            raise TypeError('native dispatch headers must be an object')
        if any(not isinstance(k, str) for k in values):
            raise ValueError('native dispatch headers invalid')
        _rust_bridge.call('native_validate_model_dispatch_headers', {'values': values})

    @classmethod
    def headers(cls, values):
        cls._validate(values)
        return cls(json.dumps(values, ensure_ascii=False, allow_nan=False).encode())

    def values(self):
        values = json.loads(self.headers_json)
        self._validate(values)
        return values


class NativePricingError(ValueError):
    """Resolved pricing failed after token settlement; caller cause is preserved."""


@dataclass(frozen=True, slots=True)
class ModelPricing:
    """One bounded resolved numeric snapshot, never a wallet authorization."""

    snapshot_json: bytes

    @staticmethod
    def _validate(values):
        _rust_bridge.call('native_validate_model_pricing', {'values': values})

    @classmethod
    def resolved(cls, values):
        cls._validate(values)
        return cls(json.dumps(values, allow_nan=False, separators=(',', ':')).encode())

    def values(self):
        if not isinstance(self.snapshot_json, bytes) or len(self.snapshot_json) > 4096:
            raise ValueError('native resolved price exceeds bound')
        values = json.loads(self.snapshot_json)
        self._validate(values)
        return values


class ModelPolicy(Protocol):
    async def reserve(self, request: ModelRequest) -> int: ...
    async def dispatch(self, request: ModelRequest) -> ModelDispatch | None: ...
    async def settle(self, result: ModelSettlement) -> ModelPricing | None: ...


class ModelControl:
    def __init__(self, client, policy, task_id, *, pricing=False, unbounded_ack=False):
        if type(unbounded_ack) is not bool:
            raise TypeError('native model callback budget selection must be explicit')
        self.client, self.policy, self.task_id = client, policy, task_id
        self.pricing, self.unbounded_ack = pricing, unbounded_ack
        self.pending = None
        self.dispatch_attempted = False
        self.next_ordinal = 1
        self.reserve_entered = False
        self.failure = None
        self.counter_policy: dict[str, Any] | None = None
        self.settlement: ModelSettlement | None = None

    async def handle(self, value, process, *, closing=False):
        owner = self.client.principal.require_owner(context='native model control')
        p_tup = (
            [self.pending.attempt_ordinal, self.pending.input_tokens,
             self.pending.max_output_tokens, self.pending.minimum_output_tokens]
            if self.pending is not None else None
        )
        step = _rust_bridge.call('native_model_step_begin', {
            'value': value, 'protocol_version': self.client.protocol_version,
            'owner': owner, 'task_id': self.task_id, 'unbounded_ack': self.unbounded_ack,
            'pending_tuple': p_tup, 'next_ordinal': self.next_ordinal,
            'dispatch_attempted': self.dispatch_attempted,
            'has_failure': self.failure is not None, 'closing': closing,
        })
        action, expires = step['action'], step['expires']
        self.__dict__.update(step['pre_state_patch'])
        if step['create_pending']:
            self.pending = ModelRequest(
                self.client.principal, self.task_id, value['attempt_ordinal'],
                value['input_tokens'], value['max_output_tokens'],
                value['minimum_output_tokens'], threading.Event(),
            )
        request = self.pending
        assert request is not None
        if closing:
            request.cancelled.set()
        had_exc, result_kind, result_int, result_headers, result_price = False, 'none', None, None, None
        try:
            if step['callback_error']:
                raise NativeProcessError(step['callback_error'])
            self.__dict__.update(step['enter_state_patch'])
            if action == 'reserve':
                call = self.policy.reserve(request)
            elif action == 'dispatch':
                call = self.policy.dispatch(request)
            else:
                self.settlement = ModelSettlement(
                    request,
                    None if step['usage_json'] is None else step['usage_json'].encode('utf-8'),
                    bool(step['settlement_unsent']),
                )
                call = self.policy.settle(self.settlement)
            work = asyncio.create_task(call)
            try:
                at = None if expires is None else asyncio.get_running_loop().time() + max(0, expires - time.monotonic_ns()) / 1e9
                async with asyncio.timeout_at(at):
                    result = await asyncio.shield(work)
            except (TimeoutError, asyncio.CancelledError) as primary:
                request.cancelled.set()
                try:
                    await _joined(work)
                except (Exception, asyncio.CancelledError) as callback_error:
                    primary.add_note('joined native model callback failed: ' + type(callback_error).__name__)
                raise
            if action == 'reserve' and type(result) is int:
                result_kind, result_int = 'int', result
            elif action == 'dispatch' and isinstance(result, ModelDispatch):
                result_kind, result_headers = 'dispatch', result.values()
            elif action == 'settle' and isinstance(result, ModelPricing):
                if not self.pricing or self.settlement is None or self.settlement.unsent:
                    raise TypeError('native pricing requires explicit sent settlement')
                try:
                    result_kind, result_price = 'pricing', result.values()
                except (ValueError, TypeError, OverflowError) as error:
                    raise NativePricingError('native resolved price validation failed') from error
            elif result is not None:
                result_kind = 'other'
        except asyncio.CancelledError:
            raise
        except Exception as error:
            had_exc = True
            if self.failure is None:
                self.failure = error
        from lib.agent_core.execution_budget import ModelBudgetExceeded
        f_kind = ('ModelBudgetExceeded' if isinstance(self.failure, ModelBudgetExceeded)
                  else 'NativePricingError' if isinstance(self.failure, NativePricingError) else None)
        fin = _rust_bridge.call('native_model_step_finish', {
            'action': action, 'protocol_version': self.client.protocol_version,
            'request_id': value['request_id'], 'expires': expires, 'now_monotonic_ns': time.monotonic_ns(),
            'had_exception': had_exc, 'cancelled': request.cancelled.is_set(),
            'pricing': self.pricing, 'has_settlement': self.settlement is not None,
            'settlement_unsent': self.settlement.unsent if self.settlement is not None else False,
            'minimum_output_tokens': request.minimum_output_tokens,
            'max_output_tokens': request.max_output_tokens,
            'frame_bytes': self.client.budget.frame_bytes,
            'result_kind': result_kind, 'result_int': result_int,
            'result_headers': result_headers, 'result_price': result_price,
            'failure_kind': f_kind,
            'failure_budget_reason': self.failure.reason if isinstance(self.failure, ModelBudgetExceeded) else None,
        })
        if fin['validation_error'] and self.failure is None:
            cls = {'TypeError': TypeError, 'NativePricingError': NativePricingError}.get(fin['validation_error_class'], ValueError)
            self.failure = cls(fin['validation_error'])
        if fin['clear_pending']:
            self.pending = None
            self.settlement = None
        if fin['should_send']:
            async with asyncio.timeout(self.client.budget.shutdown_seconds):
                process.stdin.write(_encode_reply(self.client, fin['reply_frame'], self.client.budget.frame_bytes, fin.get('reply_encoded')))
                await process.stdin.drain()

    async def abandon(self):
        if self.pending is not None:
            request = self.pending
            request.cancelled.set()
            if self.reserve_entered:
                await self.policy.settle(self.settlement or ModelSettlement(request, None, not self.dispatch_attempted))
            self.pending = None

    async def capture_checkpoint(self, request):
        _rust_bridge.call('native_model_check_checkpoint_capture', {
            'has_pending': self.pending is not None, 'has_failure': self.failure is not None,
        })
        return await self.policy.capture_checkpoint(request, self.counter_policy)

    async def restore_checkpoint(self, request, state):
        _rust_bridge.call('native_model_check_checkpoint_restore', {
            'has_pending': self.pending is not None, 'has_failure': self.failure is not None,
            'next_ordinal': self.next_ordinal, 'state': state,
        }, sanitize=True)
        await self.policy.restore_checkpoint(replace(request, state=state), state['shared_model_account'], self.counter_policy)
