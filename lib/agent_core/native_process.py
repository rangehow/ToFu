"""Thin native-agent host port: identity, sealed executable, stdio and joined exit.

Rust owns model rounds, protocol state machines, and task settlement. Composition
supplies an authorized frozen attempt configuration and admitted callbacks; this
module owns no routing, billing, repository, durable task or fallback Python loop.
"""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from functools import lru_cache
import json
import os as os
from pathlib import Path
import sys
import threading
import time
from typing import Any, Protocol, cast

from lib.agent_core import _rust_bridge
from lib.identity import PrincipalContext
from lib.log import get_logger
from .native_binary import (
    NativeConfigurationError as NativeConfigurationError,
    NativeProcessError as NativeProcessError,
    _ADD_SEALS as _ADD_SEALS,
    _ALL_SEALS as _ALL_SEALS,
    _GET_SEALS as _GET_SEALS,
    _WRITE_SEAL as _WRITE_SEAL,
    _memfd as _memfd,
    _seal,
)

logger = get_logger(__name__)
_call = _rust_bridge.call


class _EncodedObjectFrame(bytes):
    """Immutable object bytes minted only after the client's bounded encoding."""

    __slots__ = ()

    def __new__(cls, *_args, **_kwargs):
        raise TypeError('native object frames require bounded client encoding')


class NativeToolError(NativeProcessError): pass
class NativePersistenceError(NativeProcessError): pass
class NativeRoundError(NativeProcessError): pass


def valid_ack_budget(profile):
    """Shared host/application admission: explicit null or positive u64 millis (Rust-backed)."""
    return bool(_call('native_valid_ack_budget', {'profile': profile}))


def _encode_reply(client, frame: dict[str, Any], limit: int, encoded: str | None = None) -> bytes:
    if encoded is not None and type(client) is NativeProcessClient and '_encode' not in client.__dict__:
        return bytes.__new__(_EncodedObjectFrame, encoded.encode('utf-8'))
    return client._encode(frame, limit)


def _as_encoded_frame(raw_str: str) -> bytes:
    return bytes.__new__(_EncodedObjectFrame, raw_str.encode('utf-8'))


async def _send_bounded(process, payload: bytes, timeout_s: float) -> None:
    async with asyncio.timeout(timeout_s):
        process.stdin.write(payload)
        await process.stdin.drain()


async def _shield_cancel(coro, signal=None):
    """Run coroutine shielded; on cancel signal and join, returning (result, cancelled)."""
    task = asyncio.create_task(coro)
    try:
        return await asyncio.shield(task), False
    except asyncio.CancelledError:
        if signal is not None:
            signal.set()
        return await _joined(task), True


async def _shield_deadline(coro, deadline_ns: int | None, signal):
    """Run coroutine with optional monotonic-ns deadline; signal+join on timeout/cancel."""
    work = asyncio.create_task(coro)
    try:
        at = (asyncio.get_running_loop().time() + max(0, deadline_ns - time.monotonic_ns()) / 1e9
              if deadline_ns is not None else None)
        async with asyncio.timeout_at(at):
            return await asyncio.shield(work), False
    except TimeoutError:
        signal.set()
        await _joined(work)
        raise
    except asyncio.CancelledError:
        signal.set()
        return await _joined(work), True


@dataclass(frozen=True, slots=True)
class Budget:
    max_inflight: int
    binary_bytes: int
    configuration_bytes: int
    frame_bytes: int
    shutdown_seconds: float

    def __post_init__(self) -> None:
        _call('native_validate_budget', {
            'binary_bytes': self.binary_bytes, 'configuration_bytes': self.configuration_bytes,
            'frame_bytes': self.frame_bytes, 'shutdown_seconds': self.shutdown_seconds,
        })


@dataclass(frozen=True, slots=True)
class ToolRequest:
    principal: PrincipalContext
    task_id: str
    request_id: str
    name: str
    arguments: Mapping[str, Any]
    call_id: str | None = None
    caller: Any = None
    cancelled: asyncio.Event | None = None
    model_round: int | None = None
    model_call_id: str | None = None


@dataclass(frozen=True, slots=True)
class ApprovalRequest:
    principal: PrincipalContext
    task_id: str
    request_id: str
    call_id: str
    name: str
    epoch: str
    arguments_json: bytes
    caller_json: bytes
    cancelled: asyncio.Event
    remaining_seconds: float | None

    @property
    def arguments(self): return json.loads(self.arguments_json)
    @property
    def caller(self): return json.loads(self.caller_json)


class ApprovalPolicy(Protocol):
    async def decide(self, request: ApprovalRequest) -> str: ...


class _ApprovalControl:
    AUTHORITIES = frozenset({'human', 'auto_write_mode', 'agent_adjudicator',
                             'agent_git_guard_ack', 'agent_git_guard_solo', 'git_safe_write'})

    def __init__(self, client, policy, task_id, epoch, tools, profile):
        self.client, self.policy, self.task_id, self.epoch = client, policy, task_id, epoch
        self.tools, self.profile = tools, profile
        self.pending, self.ordinal, self.bytes, self.failed = {}, 0, 0, False

    def proof(self, value):
        return str(_call('native_approval_proof', {
            'name': value['name'], 'arguments': value['arguments'], 'caller': value.get('caller'),
        }, strict=True)).encode('utf-8')

    async def handle(self, value, process):
        owner = self.client.principal.require_owner(context='native approval')
        step = _call('native_approval_step_begin', {
            'value': value, 'protocol_version': self.client.protocol_version, 'owner': owner,
            'task_id': self.task_id, 'epoch': self.epoch, 'ordinal': self.ordinal, 'tools': self.tools,
            'pending_call_ids': list(self.pending.keys()), 'pending_count': len(self.pending),
            'pending_bytes': self.bytes, 'max_receipts': self.profile['receipts'],
            'max_identity_bytes': self.profile['identity_bytes'], 'frame_bytes': self.client.budget.frame_bytes,
        })
        self.__dict__.update(step['state_patch'])
        cancelled, failure, decision = False, None, 'denied'
        request = ApprovalRequest(
            self.client.principal, self.task_id, step['request_id'], step['call_id'],
            step['name'], self.epoch, step['arguments_json'].encode('utf-8'),
            step['caller_json'].encode('utf-8'), asyncio.Event(), step['remaining_seconds'],
        )
        callback, timeout = None, asyncio.timeout(request.remaining_seconds)
        try:
            callback = asyncio.create_task(self.policy.decide(request))
            try:
                async with timeout:
                    decision = await asyncio.shield(callback)
            except TimeoutError:
                if not timeout.expired(): raise
                request.cancelled.set(); await _joined(callback); decision = 'denied'
            except asyncio.CancelledError:
                owner_task = asyncio.current_task()
                if callback.cancelled() and owner_task is not None and not owner_task.cancelling():
                    raise NativeProcessError('native approval policy cancelled itself')
                cancelled = True; request.cancelled.set()
                cancel_frame = _encode_reply(self.client, {'version': self.client.protocol_version, 'type': 'cancel'},
                                             self.client.budget.frame_bytes, step.get('cancel_encoded'))
                async def stop():
                    process.stdin.write(cancel_frame); await process.stdin.drain()
                await _joined(asyncio.create_task(stop()))
                decision = await _joined(callback)
            if not isinstance(decision, str) or decision not in self.AUTHORITIES | {'denied'}:
                raise TypeError('native approval requires a declared authority or denial')
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__); failure = error
        finally:
            if callback is not None and not callback.done():
                request.cancelled.set(); await _joined(callback)
        fin = _call('native_approval_step_finish', {
            'protocol_version': self.client.protocol_version, 'request_id': step['request_id'],
            'call_id': step['call_id'], 'proof': step['proof'], 'cancelled': cancelled,
            'had_exception': failure is not None, 'pending_bytes': self.bytes,
            'frame_bytes': self.client.budget.frame_bytes, 'decision': decision if isinstance(decision, str) else None,
        })
        self.__dict__.update(fin['state_patch'])
        if fin['store_pending']:
            self.pending[fin['call_id']] = fin['proof'].encode('utf-8')
        try:
            _, ack_c = await _shield_cancel(_send_bounded(
                process,
                _encode_reply(self.client, fin['reply_frame'], self.client.budget.frame_bytes, fin.get('reply_encoded')),
                self.client.budget.shutdown_seconds,
            ))
            cancelled = cancelled or ack_c
        except Exception as error:
            if failure is None: raise NativeProcessError('native approval decision delivery failed') from error
        if failure is not None: raise NativeProcessError('native approval policy failed') from failure
        if cancelled: raise asyncio.CancelledError

    def consume(self, value):
        res = _call('native_approval_consume', {
            'value': value, 'tools': self.tools, 'pending_bytes': self.bytes,
            'pending': {k: v.decode('utf-8', 'replace') if isinstance(v, (bytes, bytearray)) else str(v) for k, v in self.pending.items()},
        })
        if res['pop_call_id'] is not None:
            self.pending.pop(res['pop_call_id'], None)
            self.bytes = int(res['new_bytes'])
        if not res['valid']:
            raise NativeProcessError(res['error'])


@dataclass(frozen=True, slots=True)
class RoundRequest:
    principal: PrincipalContext
    task_id: str
    request_id: str
    round: int
    history_messages: int
    messages: list[dict] | None = None
    deadline_monotonic_ns: int | None = None


@dataclass(frozen=True, slots=True)
class RoundPreparation:
    messages: list[dict]
    wire_tools: list[dict]


class NativeToolOrder:
    """Call order of one settled response under concurrent native dispatch."""

    __slots__ = ('_plan',)

    def __init__(self): self._plan: dict[str, list[str]] | None = None

    def bind(self, plan: Mapping[str, Sequence[str]]) -> None:
        if self._plan is not None: raise ValueError('native tool order is already bound')
        if not isinstance(plan, Mapping) or any(
            not isinstance(k, str) or isinstance(v, (str, bytes)) or not isinstance(v, Sequence) for k, v in plan.items()
        ):
            raise ValueError('native tool order maps call IDs to unique earlier call IDs')
        self._plan = _call('native_validate_tool_order', {'plan': {k: list(v) for k, v in plan.items()}})

    @property
    def plan(self) -> dict[str, list[str]] | None:
        return None if self._plan is None else {call: list(earlier) for call, earlier in self._plan.items()}


@dataclass(frozen=True, slots=True)
class RoundSettlement:
    request: RoundRequest
    evidence: Mapping[str, Any]
    cancelled: threading.Event | None = None
    tool_order: NativeToolOrder | None = None


class RoundPolicy(Protocol):
    async def reserve(self, request: RoundRequest) -> bool: ...
    async def settle(self, result: RoundSettlement) -> None: ...


@dataclass(frozen=True, slots=True)
class ProgressLimits:
    no_progress_rounds: int = 0
    nonretryable_failure_rounds: int = 0

    def __post_init__(self):
        _call('native_validate_progress_limits', {
            'no_progress_rounds': self.no_progress_rounds,
            'nonretryable_failure_rounds': self.nonretryable_failure_rounds,
        })


@dataclass(frozen=True, slots=True)
class ProgressRequest:
    principal: PrincipalContext
    task_id: str
    round: int
    tool_calls: int
    cancelled: threading.Event
    deadline_monotonic_ns: int | None = None


class ProgressPolicy(Protocol):
    limits: ProgressLimits
    async def observe(self, request: ProgressRequest) -> Mapping[str, Any]: ...


class _ProgressControl:
    def __init__(self, rounds, policy):
        self.rounds, self.policy, self.last_round, self.failure = rounds, policy, -1, None

    async def handle(self, value, process, *, closing=False):
        rounds = self.rounds
        owner = rounds.client.principal.require_owner(context='native round policy')
        step = _call('native_progress_step_begin', {
            'value': value, 'protocol_version': rounds.client.protocol_version, 'owner': owner,
            'task_id': rounds.task_id, 'has_pending_round': rounds.pending is not None,
            'settled_progress_ready': bool(rounds.settled_progress_ready), 'next_round': rounds.next_round,
            'settled_round': rounds.settled_round, 'last_progress_round': self.last_round,
            'settled_deadline': rounds.settled_deadline, 'now_monotonic_ns': time.monotonic_ns(),
        }, sanitize=True)
        self.__dict__.update(step['state_patch'])
        if step['expired']: return
        signal = threading.Event()
        if closing: signal.set()
        request = ProgressRequest(rounds.client.principal, rounds.task_id, step['round'],
                                  step['tool_calls'], signal, rounds.settled_deadline)
        observation, accepted, cancelled = step['default_observation'], False, False
        try:
            result, cancelled = await _shield_deadline(self.policy.observe(request), request.deadline_monotonic_ns, signal)
            fin = _call('native_progress_step_finish', {
                'protocol_version': rounds.client.protocol_version, 'request_id': step['request_id'],
                'result': result, 'signal_set': signal.is_set(), 'frame_bytes': rounds.client.budget.frame_bytes,
            }, sanitize=True)
            if type(rounds.client) is not NativeProcessClient or '_encode' in rounds.client.__dict__:
                rounds.client._encode(fin['reply_frame'], rounds.client.budget.frame_bytes)
            observation, accepted = fin['observation'], bool(fin['accepted'])
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__); self.failure = error
        if request.deadline_monotonic_ns is None or time.monotonic_ns() < request.deadline_monotonic_ns:
            async def send_reply():
                async with asyncio.timeout(rounds.client.budget.shutdown_seconds):
                    await rounds.send(process, 'progress_decision', step['request_id'], accepted=accepted, observation=observation)
            _, r_c = await _shield_cancel(send_reply(), signal)
            cancelled = cancelled or r_c
        if cancelled: raise asyncio.CancelledError


@dataclass(frozen=True, slots=True)
class CheckpointRequest:
    principal: PrincipalContext
    task_id: str
    action: str
    round: int
    epoch: str
    binding: str
    cancelled: threading.Event
    deadline_monotonic_ns: int | None = None
    state: Mapping[str, Any] | None = None


@dataclass(frozen=True, slots=True)
class CheckpointTerminalRequest:
    principal: PrincipalContext
    task_id: str
    epoch: str
    binding: str
    terminal: TerminalRequest
    suspended: bool
    cancelled: threading.Event


class CheckpointPolicy(Protocol):
    binding: str
    async def load(self, request: CheckpointRequest) -> Mapping[str, Any] | None: ...
    async def begin(self, request: CheckpointRequest) -> None: ...
    async def complete(self, request: CheckpointRequest) -> str: ...
    async def seal(self, request: CheckpointTerminalRequest) -> str: ...


def checkpoint_state_digest(state: Mapping[str, Any]) -> str:
    """Bind a restored snapshot without retaining another message history (Rust-backed)."""
    return str(_call('native_checkpoint_state_digest', {'state': state}, strict=True))


def reconciled_tool_observations(state: Mapping[str, Any], result) -> list[dict]:
    """Freeze exactly one observation per saved occurrence in original order (Rust-backed)."""
    return _call('native_reconciled_tool_observations', {'state': state, 'result': result}, strict=True)


class _CheckpointControl:
    def __init__(self, rounds, policy, epoch):
        self.rounds, self.policy, self.epoch = rounds, policy, epoch
        self.policy: Any = policy
        from lib.agent_core.native_model_control import ModelControl
        self.model: ModelControl | None = None
        self.priced = self.tree_usage = self.actor_usage = self.loaded = self.suspended = False
        self.binding = policy.binding
        self.inflight = self.failure = self.pending_round = self.recovery_digest = None
        self.pending_tools = getattr(policy, 'supports_pending_tools', False) is True

    def state_identity(self, state: object) -> None:
        owner = self.rounds.client.principal.require_owner(context='native checkpoint')
        subset = ({k: state[k] for k in ('format', 'owner_user_id', 'task_id', 'epoch', 'binding', 'next_round') if k in state}
                  if isinstance(state, Mapping) else None)
        _call('native_validate_checkpoint_state_identity', {
            'state': subset, 'owner': owner, 'task_id': self.rounds.task_id, 'epoch': self.epoch, 'binding': self.binding,
        })

    def account_identity(self, account):
        _call('native_validate_checkpoint_account_identity', {
            'account': dict(account) if isinstance(account, Mapping) else account,
            'actor_usage': self.actor_usage, 'task_id': self.rounds.task_id,
        })

    async def handle(self, value, process, *, closing=False):
        rounds = self.rounds
        if self.failure is not None:
            raise NativeProcessError('native checkpoint authority previously failed') from self.failure
        owner = rounds.client.principal.require_owner(context='native round policy')
        step = _call('native_checkpoint_step_begin', {
            'has_failure': False, 'value': value, 'protocol_version': rounds.client.protocol_version,
            'owner': owner, 'task_id': rounds.task_id, 'epoch': self.epoch, 'binding': self.binding,
            'has_pending_round': rounds.pending is not None, 'loaded': self.loaded, 'inflight': self.inflight,
            'next_round': rounds.next_round, 'pending_tools': self.pending_tools, 'pending_round': self.pending_round,
            'settled_round': rounds.settled_round, 'settled_progress_ready': bool(rounds.settled_progress_ready),
            'has_progress': rounds.progress is not None,
            'progress_last_round': rounds.progress.last_round if rounds.progress is not None else -1,
            'recovery_digest': self.recovery_digest, 'now_monotonic_ns': time.monotonic_ns(),
        }, sanitize=True)
        self.__dict__.update(step['state_patch'])
        action, number, deadline, state = step['action'], step['round'], step['deadline'], value.get('state')
        if step['expired']: return
        signal = threading.Event()
        if closing: signal.set()
        request = CheckpointRequest(rounds.client.principal, rounds.task_id, action, number,
                                    self.epoch, self.binding, signal, deadline, state)
        accepted, cancelled, disposition, loaded, observations = False, False, 'continue', None, None
        try:
            async def invoke():
                candidate = request
                if self.model is not None and action in {'pending', 'complete'}:
                    cap = {'task_id': rounds.task_id, 'protocol_version': rounds.client.protocol_version,
                           'frame_bytes': rounds.client.budget.frame_bytes, 'actor_usage': self.actor_usage,
                           'tree_usage': self.tree_usage, 'priced': self.priced}
                    _call('native_checkpoint_validate_capture', {**cap, 'stage': 'pre', 'state': candidate.state})
                    captured = await self.model.capture_checkpoint(request)
                    candidate = replace(request, state=_call('native_checkpoint_validate_capture', {
                        **cap, 'stage': 'account', 'state': candidate.state,
                        'captured': dict(captured) if isinstance(captured, Mapping) else captured,
                    }, sanitize=True)['state'])
                    if self.priced:
                        fees = rounds.policy.capture_fee_checkpoint(request, candidate.state)
                        candidate = replace(candidate, state=_call('native_checkpoint_validate_capture', {
                            **cap, 'stage': 'fees', 'state': candidate.state,
                            'fees': dict(fees) if isinstance(fees, Mapping) else None,
                        }, sanitize=True)['state'])
                callback = getattr(self.policy, action, None)
                if not callable(callback):
                    raise NativeProcessError('native checkpoint callback is missing')
                result: Any = await cast(Callable[[CheckpointRequest], Awaitable[Any]], callback)(candidate)
                if action == 'load' and result is not None:
                    _call('native_checkpoint_validate_load', {
                        'result': dict(result) if isinstance(result, Mapping) else result,
                        'owner': owner, 'task_id': rounds.task_id, 'epoch': self.epoch, 'binding': self.binding,
                        'pending_tools': self.pending_tools, 'has_model': self.model is not None,
                        'actor_usage': self.actor_usage, 'tree_usage': self.tree_usage,
                    }, sanitize=True)
                    if self.model is not None:
                        fee_commit = rounds.policy.prepare_fee_checkpoint_restore(request, result) if self.priced else None
                        if self.priced and not callable(fee_commit):
                            raise NativeProcessError('native fee restore requires a prepared commit')
                        await self.model.restore_checkpoint(request, result)
                        if fee_commit is not None and fee_commit() is not None:
                            raise NativeProcessError('native fee restore commit must return None')
                return result
            result, cancelled = await _shield_deadline(invoke(), deadline, signal)
            fin_result = (
                (None if result is None else True) if action in {'begin', 'pending'}
                else (result if isinstance(result, str) else None) if action == 'complete'
                else (dict(result) if isinstance(result, Mapping) else result) if action == 'load'
                else result
            )
            fin = _call('native_checkpoint_step_finish', {
                'action': action, 'number': number, 'request_id': value['request_id'],
                'protocol_version': rounds.client.protocol_version, 'owner': owner, 'task_id': rounds.task_id,
                'epoch': self.epoch, 'binding': self.binding, 'state': state, 'result': fin_result,
                'recovery_digest': self.recovery_digest, 'deadline': deadline,
                'signal_set': signal.is_set(), 'frame_bytes': rounds.client.budget.frame_bytes,
            }, strict=(action == 'reconcile'), sanitize=(action != 'reconcile'))
            self.__dict__.update(fin['ckpt_patch'])
            rounds.__dict__.update(fin['rounds_patch'])
            if not fin['ok']:
                raise (NativeConfigurationError if fin.get('error_type') == 'NativeConfigurationError' else NativeProcessError)(fin['error'])
            accepted, disposition, loaded, observations = bool(fin['accepted']), str(fin['disposition']), fin.get('loaded'), fin.get('observations')
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__); self.failure = error
        if deadline is None or time.monotonic_ns() < deadline:
            async def send_reply():
                async with asyncio.timeout(rounds.client.budget.shutdown_seconds):
                    await rounds.send(
                        process, 'checkpoint_decision', value['request_id'], accepted=accepted, disposition=disposition,
                        **({'state': loaded} if loaded is not None else {}),
                        **({'tool_observations': observations} if observations is not None else {}),
                    )
            _, r_c = await _shield_cancel(send_reply(), signal)
            cancelled = cancelled or r_c
        if cancelled: raise asyncio.CancelledError


class _RoundControl:
    def __init__(self, client, policy, task_id, prepare_history=False, preparation_bytes=None, progress_policy=None, checkpoint_policy=None, epoch=None, prepare_tools=False, concurrent_tools=False):
        self.client, self.policy, self.task_id, self.concurrent_tools = client, policy, task_id, concurrent_tools
        self.pending = self.settled_round = self.settled_deadline = self.preparation_failure = None
        self.attempted = self.settled_progress_ready = False
        self.next_round = 0
        self.progress = _ProgressControl(self, progress_policy) if progress_policy is not None else None
        self.checkpoint = _CheckpointControl(self, checkpoint_policy, epoch) if checkpoint_policy is not None else None
        self.prepare_history, self.prepare_tools = prepare_history, prepare_tools
        self.preparation_bytes = preparation_bytes or client.budget.frame_bytes

    async def acknowledge(self, process, request_id, accepted, **values):
        async with asyncio.timeout(self.client.budget.shutdown_seconds):
            await self.send(process, 'round_ack', request_id, accepted=accepted, **values)

    async def send(self, process, kind, request_id, **values):
        process.stdin.write(self.client._encode(
            {'version': self.client.protocol_version, 'type': kind, 'request_id': request_id, **values},
            self.client.budget.frame_bytes,
        ))
        await process.stdin.drain()

    def identity(self, value):
        owner = self.client.principal.require_owner(context='native round policy')
        subset = {k: value[k] for k in ('version', 'owner_user_id', 'task_id', 'round', 'request_id') if k in value}
        _call('native_validate_round_identity', {
            'value': subset, 'protocol_version': self.client.protocol_version, 'owner': owner, 'task_id': self.task_id,
        })

    async def handle(self, value, process, *, closing=False):
        owner = self.client.principal.require_owner(context='native round policy')
        msgs = value.get('messages')
        req_val = {k: value[k] for k in ('version', 'owner_user_id', 'task_id', 'round', 'request_id', 'type', 'history_messages', 'deadline_monotonic_ns') if k in value}
        if 'messages' in value:
            req_val['messages'] = [{} if isinstance(r, dict) else None for r in msgs] if isinstance(msgs, list) else msgs
        step = _call('native_round_step_begin', {
            'value': req_val, 'protocol_version': self.client.protocol_version, 'owner': owner, 'task_id': self.task_id,
            'has_checkpoint': self.checkpoint is not None, 'has_progress': self.progress is not None,
            'has_pending': self.pending is not None, 'next_round': self.next_round, 'prepare_history': self.prepare_history,
        }, sanitize=True)
        route = step['route']
        if route == 'checkpoint': return await self.checkpoint.handle(value, process, closing=closing)
        if route == 'progress': return await self.progress.handle(value, process, closing=closing)
        if route == 'round_request':
            self.__dict__.update(step['state_patch'])
            deadline = value.get('deadline_monotonic_ns')
            request = RoundRequest(self.client.principal, self.task_id, value['request_id'],
                                   value['round'], value['history_messages'], msgs, deadline)
            cancelled, approved, prepared, prepared_tools = False, False, None, None
            if not closing:
                if self.prepare_history:
                    try:
                        preparation = asyncio.create_task(self.policy.prepare(request))
                        try:
                            prepared = await asyncio.shield(preparation)
                        except asyncio.CancelledError:
                            preparation.cancel()
                            try: await _joined(preparation)
                            except asyncio.CancelledError: pass
                            raise
                        is_rp = isinstance(prepared, RoundPreparation)
                        if self.prepare_tools and is_rp:
                            prepared_tools, prepared = prepared.wire_tools, prepared.messages
                        prep_res = _call('native_round_validate_prep', {
                            'protocol_version': self.client.protocol_version, 'request_id': value['request_id'],
                            'prepare_tools': self.prepare_tools, 'is_round_preparation': is_rp,
                            'preparation_bytes': self.preparation_bytes,
                            'prepared_messages': prepared, 'prepared_tools': prepared_tools,
                        }, strict=True)
                        request = RoundRequest(request.principal, request.task_id, request.request_id, request.round,
                                               int(prep_res['history_messages']), prepared, request.deadline_monotonic_ns)
                    except Exception as error:
                        self.preparation_failure = error
                        if deadline is not None and time.monotonic_ns() >= deadline: return
                        await self.send(process, 'round_decision', value['request_id'], approved=False, preparation_failed=True)
                        return
                try:
                    approved, cancelled = await _shield_cancel(self.policy.reserve(request))
                except Exception as error:
                    raise NativeRoundError('native round reservation callback failed') from error
            fin = _call('native_round_finish_reserve', {
                'approved': approved if type(approved) is bool else None,
                'protocol_version': self.client.protocol_version, 'request_id': value['request_id'],
                'prepare_history': self.prepare_history, 'prepare_tools': self.prepare_tools,
                'prepared': prepared if self.prepare_history and approved is True else None,
                'prepared_tools': prepared_tools if self.prepare_tools and approved is True else None,
            })
            if not fin['ok']: raise NativeRoundError(fin['error'])
            self.__dict__.update(fin['state_patch'])
            if fin['set_pending']: self.pending = request
            if cancelled: raise asyncio.CancelledError
            await self.send(
                process, 'round_decision', value['request_id'], approved=approved,
                **({'messages': prepared} if self.prepare_history and approved else {}),
                **({'wire_tools': prepared_tools} if self.prepare_tools and approved else {}),
            )
            return
        request, ev_raw = self.pending, value.get('evidence')
        s_begin = _call('native_round_settlement_begin', {
            'value': {'request_id': value.get('request_id'), 'round': value.get('round'),
                      'evidence': {'kind': ev_raw.get('kind')} if isinstance(ev_raw, dict) else ev_raw},
            'pending_request_id': request.request_id if request is not None else None,
            'pending_round': request.round if request is not None else None,
            'concurrent_tools': self.concurrent_tools,
        }, sanitize=True)
        assert request is not None
        evidence = value['evidence']
        self.__dict__.update(s_begin['state_patch'])
        cancelled, settlement_cancelled = False, threading.Event()
        if closing: settlement_cancelled.set()
        order = NativeToolOrder() if s_begin['need_tool_order'] else None
        try:
            try:
                result, cancelled = await _shield_cancel(
                    self.policy.settle(RoundSettlement(request, evidence, settlement_cancelled, order)),
                    settlement_cancelled,
                )
                s_fin = _call('native_round_settlement_finish', {
                    'result_is_none': result is None, 'need_tool_order': order is not None,
                    'tool_order_plan': order.plan if order is not None else None,
                    'protocol_version': self.client.protocol_version, 'request_id': value['request_id'],
                    'pending_round': request.round, 'pending_deadline': request.deadline_monotonic_ns,
                    'evidence': {'kind': evidence.get('kind'), 'provider_state': evidence.get('provider_state')},
                })
            except Exception as error:
                try: await self.acknowledge(process, value['request_id'], False)
                except (OSError, TimeoutError): pass
                raise NativeRoundError('native round settlement callback failed') from error
            _, ack_c = await _shield_cancel(self.acknowledge(
                process, value['request_id'], True, **({'tool_order': order.plan} if order is not None else {}),
            ))
            cancelled = cancelled or ack_c
            self.__dict__.update(s_fin['state_patch'])
        finally:
            self.pending = None
        if cancelled: raise asyncio.CancelledError

    async def abandon(self):
        if self.pending is not None and not self.attempted:
            request, self.attempted = self.pending, True
            try:
                if await self.policy.settle(RoundSettlement(request, {'kind': 'abandoned'})) is not None:
                    raise TypeError('native settlement callback must return None')
            except Exception as error:
                raise NativeRoundError('native abandoned settlement callback failed') from error
            finally:
                self.pending = None


@dataclass(frozen=True, slots=True)
class TerminalRequest:
    principal: PrincipalContext
    task_id: str
    operation_id: str
    attempt: int
    event_json: bytes
    receipt_json: bytes
    usage_summary_json: bytes | None = None

    @property
    def event(self) -> dict: return json.loads(self.event_json)
    @property
    def receipt(self) -> dict: return json.loads(self.receipt_json)


class TerminalPolicy(Protocol):
    async def persist(self, request: TerminalRequest) -> str: ...


@dataclass(frozen=True, slots=True)
class TextDelta:
    principal: PrincipalContext
    task_id: str
    sequence: int
    channel: str
    text: str


class _TextControl:
    def __init__(self, client, callback, task_id, byte_limit):
        self.client, self.callback, self.task_id = client, callback, task_id
        self.limit, self.bytes, self.sequence, self.failed = byte_limit, 0, 0, False

    async def handle(self, value, process):
        owner = self.client.principal.require_owner(context='native text')
        step = _call('native_text_step', {
            'phase': 'begin', 'value': value, 'protocol_version': self.client.protocol_version,
            'owner': owner, 'task_id': self.task_id, 'last_sequence': self.sequence,
            'accumulated_bytes': self.bytes, 'byte_limit': self.limit, 'failed': self.failed,
        })
        self.__dict__.update(step['state_patch'])
        cancelled, failure, result_is_none = False, None, True
        if step['should_invoke']:
            try:
                result, cancelled = await _shield_cancel(self.callback(TextDelta(
                    self.client.principal, self.task_id, int(step['sequence']), value['channel'], value['text'],
                )))
                result_is_none = result is None
            except Exception as error:
                logger.debug('handle failure handled: %s', type(error).__name__); failure = error
        fin = _call('native_text_step', {
            'phase': 'finish', 'protocol_version': self.client.protocol_version, 'request_id': value['request_id'],
            'had_exception': failure is not None, 'result_is_none': result_is_none,
            'failed': self.failed, 'frame_bytes': self.client.budget.frame_bytes,
        })
        self.__dict__.update(fin['state_patch'])
        if failure is None and fin['invalid_result_error']:
            failure = TypeError(fin['invalid_result_error'])
        try:
            _, ack_c = await _shield_cancel(_send_bounded(
                process,
                _encode_reply(self.client, fin['ack_frame'], self.client.budget.frame_bytes, fin.get('ack_encoded')),
                self.client.budget.shutdown_seconds,
            ))
            cancelled = cancelled or ack_c
        except Exception as error:
            if failure is None: raise NativeProcessError('native text ACK failed') from error
        if failure is not None: raise NativeProcessError('native text callback failed') from failure
        if cancelled: raise asyncio.CancelledError


def validate_usage_summary(summary):
    """Validate the selected additive projection via pure-Rust."""
    return _call('native_validate_usage_summary', {'summary': summary})


class _TerminalControl:
    def __init__(self, client, policy, task_id, profile, checkpoint=None):
        self.client, self.policy, self.task_id, self.checkpoint = client, policy, task_id, checkpoint
        self.operation, self.limit = profile['operation_id'], profile['attempts']
        self.usage_summary = profile.get('usage_summary', False)
        self.completion_reference = profile.get('completion_reference', False)
        self.retry_reference = profile.get('retry_reference', False)
        self.checkpoint_sealed = self.retry_ready = self.accepted = False
        self.frozen_status = self.frozen = None
        self.ordinal = 0

    def encode(self, value): return self.client._encode(value, self.client.budget.frame_bytes)

    async def handle(self, value, process):
        owner, fr = self.client.principal.require_owner(context='native persistence'), self.frozen
        step = _call('native_terminal_step_begin', {
            'value': value, 'protocol_version': self.client.protocol_version, 'owner': owner,
            'task_id': self.task_id, 'operation': self.operation, 'ordinal': self.ordinal,
            'limit': self.limit, 'accepted': self.accepted, 'retry_reference': self.retry_reference,
            'retry_ready': self.retry_ready, 'has_frozen': fr is not None, 'frozen_status': self.frozen_status,
            'frozen_event_str': fr[0].decode('utf-8') if fr is not None else None,
            'frozen_receipt_str': fr[1].decode('utf-8') if fr is not None else None,
            'frozen_suspended': fr[2] if fr is not None else None,
            'frozen_summary_str': fr[3].decode('utf-8') if fr is not None and fr[3] is not None else None,
            'has_checkpoint': self.checkpoint is not None,
            'checkpoint_suspended': bool(self.checkpoint.suspended) if self.checkpoint is not None else False,
            'usage_summary': self.usage_summary, 'frame_bytes': self.client.budget.frame_bytes,
        }, sanitize=True)
        self.__dict__.update(step['state_patch'])
        if step['use_frozen']:
            assert fr is not None
            event, receipt, suspended, summary_json = fr
        else:
            event, receipt, suspended = _as_encoded_frame(step['event_str']), _as_encoded_frame(step['receipt_str']), step['suspended']
            summary_json = _as_encoded_frame(step['summary_str']) if step['summary_str'] is not None else None
            self.frozen = event, receipt, suspended, summary_json
        request = TerminalRequest(self.client.principal, self.task_id, self.operation, self.ordinal, event, receipt, summary_json)
        cancelled, decision, failure, signal = False, 'rejected', None, threading.Event()
        async def persist():
            if self.checkpoint is not None and not self.checkpoint_sealed:
                sealed = await self.checkpoint.policy.seal(CheckpointTerminalRequest(
                    self.client.principal, self.task_id, self.checkpoint.epoch,
                    self.checkpoint.binding, request, suspended, signal,
                ))
                if type(sealed) is not str or sealed not in {'accepted', 'retry', 'rejected'}:
                    raise TypeError('native checkpoint seal requires accepted/retry/rejected')
                if sealed != 'accepted': return sealed
                self.checkpoint_sealed = True
            return await self.policy.persist(request)
        try:
            decision, cancelled = await _shield_cancel(persist(), signal)
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__); failure = error
        fin = _call('native_terminal_step_finish', {
            'protocol_version': self.client.protocol_version, 'operation': self.operation,
            'ordinal': self.ordinal, 'limit': self.limit, 'had_exception': failure is not None,
            'frame_bytes': self.client.budget.frame_bytes, 'decision': decision if type(decision) is str else None,
        })
        if failure is None and fin['decision_error']:
            failure = (TypeError if fin['decision_error_type'] == 'TypeError' else NativePersistenceError)(fin['decision_error'])
        try:
            _, ack_c = await _shield_cancel(_send_bounded(
                process,
                _encode_reply(self.client, fin['ack_frame'], self.client.budget.frame_bytes, fin.get('ack_encoded')),
                self.client.budget.shutdown_seconds,
            ))
            cancelled = cancelled or ack_c
        except OSError as error:
            raise NativePersistenceError('native persistence ACK transport failed') from error
        self.__dict__.update(fin['state_patch'])
        if failure is not None: raise NativePersistenceError('native persistence callback failed') from failure
        if fin['rejected']: raise NativePersistenceError('native persistence was rejected')
        if cancelled: raise asyncio.CancelledError

    def resolve_reference(self, frame):
        return _call('native_terminal_resolve_reference', {
            'frame': frame, 'completion_reference': self.completion_reference, 'accepted': self.accepted,
            'frozen_event_str': self.frozen[0].decode('utf-8') if self.frozen is not None else None,
            'protocol_version': self.client.protocol_version,
            'owner': self.client.principal.require_owner(context='terminal reference'),
            'task_id': self.task_id, 'operation': self.operation, 'ordinal': self.ordinal,
        }, sanitize=True)

    def confirm(self, event):
        _call('native_terminal_confirm', {
            'accepted': self.accepted,
            'frozen_event_str': self.frozen[0].decode('utf-8') if self.frozen is not None else None,
            'event': event, 'frame_bytes': self.client.budget.frame_bytes,
        }, strict=True)


@lru_cache(maxsize=1)
def _model_content_validators():
    return ()


def validate_model_content(content):
    """Validate declared canonical text/image blocks via pure-Rust, returning identity."""
    _call('native_validate_model_content', {'content': content})
    return content


ToolCallback = Callable[[ToolRequest], Awaitable[str | list[dict]]]


async def _joined(task):
    """Repeated cancellation cannot abandon a started acquisition/cleanup."""
    task = asyncio.ensure_future(task)
    while True:
        try: return await asyncio.shield(task)
        except asyncio.CancelledError:
            if task.done(): return task.result()


_CFG_KEYS = (
    'owner_user_id', 'version', 'type', 'tool_feedback', 'tools', 'parallel_tool_names',
    'task_id', 'approval_control', 'epoch', 'output_bytes', 'rounds', 'text_progress',
    'round_preparation', 'round_preparation_bytes', 'round_control', 'concurrent_tool_dispatch',
    'tool_sibling_control', 'progress_control', 'no_progress_rounds', 'nonretryable_failure_rounds',
    'checkpoint_control', 'checkpoint_binding', 'checkpoint_pending_tools', 'model_control',
    'model_counter', 'token_admission', 'wire_tool_preparation', 'wire_tools',
    'checkpoint_shared_account', 'checkpoint_fee_projection', 'checkpoint_fee_executor_origins',
    'checkpoint_tree_usage', 'checkpoint_actor_account', 'checkpoint_fee_payer_origins',
    'terminal_persistence', 'checkpoint_terminal_fence',
)
_NORM_KEYS = (
    'tool_result_join', 'text_progress', 'round_preparation', 'round_preparation_bytes',
    'round_control', 'progress_control', 'no_progress_rounds', 'nonretryable_failure_rounds',
    'checkpoint_control', 'checkpoint_binding', 'checkpoint_frame_bytes', 'checkpoint_pending_tools',
    'checkpoint_fee_projection', 'checkpoint_fee_executor_origins', 'checkpoint_fee_payer_origins',
    'checkpoint_terminal_fence',
)


class NativeProcessClient:
    """One-loop bounded host adapter for a separately verified native artifact."""

    def __init__(self, *, binary: Path, sha256: str, protocol_version: str, principal: PrincipalContext, budget: Budget) -> None:
        if not isinstance(principal, PrincipalContext):
            raise NativeConfigurationError('native host requires an explicit principal')
        principal.require_owner(context='native process client')
        _call('native_validate_client_init', {
            'platform': sys.platform, 'binary_is_abs': isinstance(binary, Path) and binary.is_absolute(),
            'sha256': sha256, 'protocol_version': protocol_version,
        }, sanitize=True)
        if not isinstance(budget, Budget):
            raise NativeConfigurationError('native host requires an explicit budget')
        self.principal, self.budget, self.binary, self.sha256, self.protocol_version = principal, budget, binary, sha256, protocol_version
        self._loop = self._image = self._closing = self._archive_version = self._shared_image = self._worker_pool = None
        self._runs: dict[asyncio.Task, asyncio.Future] = {}
        self._tool_callbacks: set[asyncio.Task] = set()
        self._closed = False

    @classmethod
    def from_archive(cls, *, archive: Path, sha256: str, application_version: str, principal: PrincipalContext, budget: Budget):
        if not isinstance(application_version, str) or not application_version:
            raise NativeConfigurationError('native archive application version is required')
        from lib.agent_core.native_content_contract import NATIVE_STDIO_CONTRACT
        client = cls(binary=archive, sha256=sha256, protocol_version=NATIVE_STDIO_CONTRACT, principal=principal, budget=budget)
        client._archive_version = application_version
        return client

    @classmethod
    def from_shared_archive(cls, *, image, principal: PrincipalContext, budget: Budget):
        from lib.agent_core.native_image import NativeArchiveImage
        if not isinstance(image, NativeArchiveImage):
            raise NativeConfigurationError('native shared archive requires an owned image')
        client = cls.from_archive(archive=image.archive, sha256=image.sha256,
                                  application_version=image.application_version, principal=principal, budget=budget)
        client._shared_image = image
        return client

    @classmethod
    def from_shared_image(cls, *, image, principal: PrincipalContext, budget: Budget):
        from lib.agent_core.native_image import NativeArchiveImage, NativeExecutableImage
        if isinstance(image, NativeArchiveImage):
            return cls.from_shared_archive(image=image, principal=principal, budget=budget)
        if not isinstance(image, NativeExecutableImage):
            raise NativeConfigurationError('native shared executable requires an owned image')
        from lib.agent_core.native_content_contract import NATIVE_STDIO_CONTRACT
        client = cls(binary=image.binary, sha256=image.sha256, protocol_version=NATIVE_STDIO_CONTRACT, principal=principal, budget=budget)
        client._shared_image = image
        return client

    @property
    def active_runs(self) -> int: return len(self._runs)

    def _bind_loop(self) -> None:
        loop = asyncio.get_running_loop()
        if self._loop is not None and self._loop is not loop:
            raise NativeProcessError('native host client belongs to another event loop')
        self._loop = loop

    def _encode(self, value: Any, limit: int) -> bytes:
        try:
            raw = str(_call('native_encode_bounded_frame', {'value': value, 'limit': limit}, strict=True)).encode('utf-8')
        except NativeConfigurationError:
            raise
        except RecursionError as error:
            raise NativeConfigurationError('native frame structure exceeded its budget') from error
        except (ValueError, TypeError, UnicodeError) as error:
            msg = 'native frame structure exceeded its budget' if 'Circular reference' in str(error) else 'native frame cannot be encoded'
            raise NativeConfigurationError(msg) from error
        return bytes.__new__(_EncodedObjectFrame, raw) if isinstance(value, dict) else raw

    async def _shutdown(self, process: asyncio.subprocess.Process, rounds=None, terminal=None, text=None, approvals=None, tool_failed=False, model=None) -> None:
        plan = _call('native_client_shutdown_plan', {
            'has_rounds': rounds is not None, 'has_terminal': terminal is not None,
            'has_text': text is not None, 'has_approvals': approvals is not None, 'has_model': model is not None,
            'frame_bytes': self.budget.frame_bytes, 'text_limit': text.limit if text is not None else 0,
            'process_running': process.returncode is None, 'has_stdin': process.stdin is not None,
            'tool_failed': tool_failed, 'text_failed': text is not None and text.failed,
            'approvals_failed': approvals is not None and approvals.failed, 'protocol_version': self.protocol_version,
        })
        async def discard() -> None:
            count = 0
            while True:
                if process.stdout is None: raise NativeProcessError('native shutdown output is unavailable')
                chunk = await (process.stdout.readline() if plan['line_mode'] else process.stdout.read(4096))
                if not chunk: return
                count += len(chunk)
                if plan['close_bytes'] is not None and count > plan['close_bytes']:
                    raise NativeProcessError('native shutdown output exceeded its budget')
                if plan['parse_frames']:
                    try: value = json.loads(chunk)
                    except ValueError as error: raise NativeProcessError('native shutdown protocol failed') from error
                    route = _call('native_client_classify_frame', {
                        'value': value, 'closing': True, 'has_model': model is not None,
                        'has_terminal': terminal is not None, 'has_approvals': approvals is not None,
                        'has_text': text is not None, 'has_rounds': rounds is not None,
                    }, sanitize=True)['action']
                    if route == 'model': await model.handle(value, process, closing=True)
                    elif route == 'approval': await approvals.handle(value, process)
                    elif route == 'text': await text.handle(value, process)
                    elif route == 'round': await rounds.handle(value, process, closing=True)
                    elif route == 'terminal': await terminal.handle(value, process)
                    elif route == 'terminal_committed': terminal.resolve_reference(value)
        drain = asyncio.create_task(discard())
        try:
            async with asyncio.timeout(self.budget.shutdown_seconds):
                if plan['send_cancel'] and process.stdin is not None:
                    try:
                        process.stdin.write(_encode_reply(self, {'version': self.protocol_version, 'type': 'cancel'},
                                                          self.budget.frame_bytes, plan.get('cancel_encoded')))
                        await process.stdin.drain()
                    except (BrokenPipeError, ConnectionResetError):
                        pass
                    if plan['close_stdin_after_cancel']: process.stdin.close()
                await process.wait(); await drain
        except (TimeoutError, NativeProcessError, OSError, ValueError):
            if process.returncode is None: process.kill()
            await process.wait()
        finally:
            drain.cancel(); await asyncio.gather(drain, return_exceptions=True)
            if process.stdin is not None: process.stdin.close()

    async def run(
        self, configuration: Mapping[str, Any], *, callbacks: Mapping[str, ToolCallback],
        working_directory: Path, round_policy: RoundPolicy | None = None,
        progress_policy: ProgressPolicy | None = None, checkpoint_policy: CheckpointPolicy | None = None,
        terminal_policy: TerminalPolicy | None = None, on_text: Callable[[TextDelta], Awaitable[None]] | None = None,
        approval_policy: ApprovalPolicy | None = None, model_policy=None, stop_signal=None,
    ) -> dict:
        self._bind_loop()
        if stop_signal is not None:
            from lib.agent_core.abort_signal import AbortSignal
            if not isinstance(stop_signal, AbortSignal):
                raise NativeConfigurationError('native stop requires an owned notification signal')
        if self._closed: raise NativeProcessError('native host client is closed')
        if not isinstance(working_directory, Path) or not working_directory.is_absolute():
            raise NativeConfigurationError('native working directory must be absolute')
        config, handlers = dict(configuration), dict(callbacks)
        owner = self.principal.require_owner(context='native process run')
        cfg_meta: dict[str, Any] = {k: config[k] for k in _CFG_KEYS if k in config}
        if 'template' in config:
            tpl = config['template']
            cfg_meta['template'] = {'model': tpl.get('model')} if isinstance(tpl, dict) else tpl
        if 'wire_tools' in cfg_meta: cfg_meta['wire_tools'] = True
        p_lim = getattr(progress_policy, 'limits', None) if progress_policy is not None else None
        p_ok = isinstance(p_lim, ProgressLimits) and callable(getattr(progress_policy, 'observe', None))
        validated = _call('native_validate_run_configuration', {
            'config': cfg_meta, 'protocol_version': self.protocol_version, 'owner_user_id': owner,
            'frame_bytes': self.budget.frame_bytes, 'handler_names': list(handlers.keys()),
            'handlers_callable': all(callable(h) for h in handlers.values()),
            'has_approval_policy': approval_policy is not None,
            'approval_decide_callable': callable(getattr(approval_policy, 'decide', None)),
            'has_on_text': on_text is not None, 'on_text_callable': callable(on_text),
            'has_round_policy': round_policy is not None,
            'round_reserve_settle_callable': all(callable(getattr(round_policy, n, None)) for n in ('reserve', 'settle')),
            'round_prepare_callable': callable(getattr(round_policy, 'prepare', None)),
            'has_progress_policy': progress_policy is not None, 'progress_policy_valid': p_ok,
            'progress_no_progress_rounds': p_lim.no_progress_rounds if p_ok and p_lim else 0,
            'progress_nonretryable_failure_rounds': p_lim.nonretryable_failure_rounds if p_ok and p_lim else 0,
            'has_checkpoint_policy': checkpoint_policy is not None,
            'checkpoint_binding': getattr(checkpoint_policy, 'binding', None) if checkpoint_policy is not None else None,
            'checkpoint_core_callable': all(callable(getattr(checkpoint_policy, a, None)) for a in ('load', 'begin', 'complete')),
            'checkpoint_supports_pending_tools': getattr(checkpoint_policy, 'supports_pending_tools', False) if checkpoint_policy is not None else False,
            'checkpoint_pending_callable': all(callable(getattr(checkpoint_policy, a, None)) for a in ('pending', 'reconcile')),
            'checkpoint_seal_callable': callable(getattr(checkpoint_policy, 'seal', None)),
            'has_model_policy': model_policy is not None,
            'model_core_callable': all(callable(getattr(model_policy, a, None)) for a in ('reserve', 'dispatch', 'settle')),
            'round_accepts_native_cost': getattr(round_policy, 'accepts_native_cost', False) is True,
            'model_has_pricing_hooks': getattr(model_policy, 'prepare_pricing', None) is not None or getattr(model_policy, 'pricing_resolver', None) is not None,
            'model_checkpoint_callable': all(callable(getattr(model_policy, n, None)) for n in ('capture_checkpoint', 'restore_checkpoint')),
            'round_fee_checkpoint_callable': all(callable(getattr(round_policy, n, None)) for n in ('capture_fee_checkpoint', 'prepare_fee_checkpoint_restore')),
            'has_terminal_policy': terminal_policy is not None,
            'terminal_persist_callable': callable(getattr(terminal_policy, 'persist', None)),
        })
        norm_meta = validated['config']
        for k in _NORM_KEYS:
            if k in norm_meta: config[k] = norm_meta[k]
            elif k == 'checkpoint_pending_tools': config.pop(k, None)
        task_id, concurrent = str(validated['task_id']), bool(validated['concurrent'])
        approvals = _ApprovalControl(self, approval_policy, task_id, config['epoch'], config['tools'], config['approval_control']) if approval_policy is not None else None
        text = _TextControl(self, on_text, task_id, validated['text_limit']) if on_text is not None else None
        model = None
        if model_policy is not None:
            from lib.agent_core.native_model_control import ModelControl
            model = ModelControl(self, model_policy, task_id, pricing=bool(validated['pricing']), unbounded_ack=bool(validated['unbounded_ack']))
            if validated['counter_policy'] is not None: model.counter_policy = validated['counter_policy']
        rounds = (_RoundControl(self, round_policy, task_id, config.get('round_preparation') is True,
                                config.get('round_preparation_bytes'), progress_policy, checkpoint_policy,
                                config.get('epoch'), config.get('wire_tool_preparation') is True, concurrent)
                  if round_policy is not None else None)
        if rounds is not None and rounds.checkpoint is not None:
            if validated['ckpt_has_model']: rounds.checkpoint.model = model
            rounds.checkpoint.priced, rounds.checkpoint.tree_usage, rounds.checkpoint.actor_usage = (
                bool(validated['ckpt_priced']), bool(validated['ckpt_tree_usage']), bool(validated['ckpt_actor_usage']))
        terminal = _TerminalControl(self, terminal_policy, task_id, config['terminal_persistence'],
                                    rounds.checkpoint if rounds is not None else None) if terminal_policy is not None else None
        raw = self._encode(config, self.budget.configuration_bytes)
        task = asyncio.current_task()
        if task in self._runs: raise NativeProcessError('native host runs cannot reenter the same task')
        if task is None: raise NativeProcessError('native run requires an owning async task')
        self._runs[task] = asyncio.get_running_loop().create_future()
        process = spawn = stop_watcher = tool_callbacks = None
        tool_failed = False
        stop_subscription: Any = stop_signal.subscribe_async() if stop_signal is not None else None
        try:
            if self._image is None:
                async def load_image():
                    if self._shared_image is not None:
                        return await self._shared_image.duplicate(self.budget.binary_bytes)
                    if self._archive_version is None:
                        worker = asyncio.get_running_loop().run_in_executor(None, _seal, self.binary, self.sha256, self.budget.binary_bytes)
                    else:
                        from lib.agent_core.native_artifact import seal_archive
                        worker = asyncio.get_running_loop().run_in_executor(
                            None, seal_archive, self.binary, self.sha256, self._archive_version,
                            self.budget.binary_bytes, self.budget.shutdown_seconds, self.budget.frame_bytes)
                    return await _joined(worker)
                self._image = asyncio.create_task(load_image())
            image = await asyncio.shield(self._image)
            spawn = asyncio.create_task(
                self._worker_pool.acquire(principal=self.principal, budget=self.budget, working_directory=working_directory)
                if self._worker_pool is not None else asyncio.create_subprocess_exec(
                    f'/proc/self/fd/{image.fileno()}', 'run-http-agent', str(self.budget.configuration_bytes),
                    pass_fds=(image.fileno(),), cwd=working_directory, env={'PATH': ''},
                    stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.DEVNULL, limit=self.budget.frame_bytes + 1))
            process = await asyncio.shield(spawn)
            pre_stopped = stop_signal is not None and stop_signal.is_set()
            if pre_stopped: raw = self._encode(dict(config, cancel_requested=True), self.budget.configuration_bytes)
            if process.stdin is None: raise NativeProcessError('native process input is unavailable')
            process.stdin.write(raw); await process.stdin.drain()
            if stop_subscription is not None and not pre_stopped:
                owner_task = asyncio.current_task()
                async def observe_stop():
                    await stop_subscription.future
                    if owner_task is not None: owner_task.cancel()
                stop_watcher = asyncio.create_task(observe_stop())
            from lib.agent_core.native_tool_control import NativeToolControl
            tool_callbacks = NativeToolControl(self, process, config, handlers, approvals)
            while True:
                try:
                    line = await tool_callbacks.readline()
                    if not line or not line.endswith(b'\n') or len(line) > self.budget.frame_bytes + 1:
                        raise NativeProcessError('native output frame is missing or oversized')
                    value = json.loads(line)
                except (ValueError, UnicodeError) as error:
                    raise NativeProcessError('native output protocol failed') from error
                if isinstance(value, dict) and value.get('type') != 'tool_request':
                    await tool_callbacks.settle()
                cls_res = _call('native_client_classify_frame', {
                    'value': {'type': value.get('type')} if isinstance(value, dict) else value, 'closing': False,
                    'has_model': model is not None, 'model_has_pending': model is not None and model.pending is not None,
                    'model_has_failure': model is not None and model.failure is not None,
                    'has_terminal': terminal is not None, 'terminal_completion_reference': terminal is not None and terminal.completion_reference,
                    'has_approvals': approvals is not None, 'has_text': text is not None,
                    'has_rounds': rounds is not None, 'rounds_has_pending': rounds is not None and rounds.pending is not None,
                }, sanitize=True)
                action = cls_res['action']
                if action == 'tool':
                    _call('native_validate_tool_request', {
                        'value': {k: value[k] for k in ('version', 'owner_user_id', 'task_id', 'request_id', 'arguments', 'name', 'model_call_id', 'model_round') if k in value},
                        'protocol_version': self.protocol_version, 'owner': owner, 'task_id': task_id,
                        'handler_names': list(handlers.keys()), 'parallel_names': config.get('parallel_tool_names', []), 'concurrent': concurrent,
                    })
                    tool_callbacks.submit(value)
                elif action == 'model': await model.handle(value, process)
                elif action == 'approval': await approvals.handle(value, process)
                elif action == 'text': await text.handle(value, process)
                elif action == 'round': await rounds.handle(value, process)
                elif action == 'terminal':
                    if stop_watcher is not None:
                        stop_watcher.cancel()
                        try: await _joined(stop_watcher)
                        except asyncio.CancelledError: pass
                        stop_watcher = None
                    if stop_subscription is not None: stop_subscription.close(); stop_subscription = None
                    if cls_res['model_preceded_error']: raise NativeProcessError('native terminal preceded model settlement')
                    if cls_res['need_model_abandon']: await _joined(asyncio.create_task(model.abandon()))
                    if cls_res['missing_terminal']: raise NativePersistenceError('native persistence policy was not supplied')
                    await terminal.handle(value, process)
                elif action == 'raise_model_failure':
                    raise NativeProcessError('native model callback failed') from model.failure
                else:
                    if action == 'terminal_committed': value = terminal.resolve_reference(value)
                    pre = _call('native_client_validate_terminal_exit', {
                        'phase': 'pre_wait', 'value': {'status': value.get('status'), 'type': value.get('type')},
                    }, sanitize=True)
                    if terminal is not None and not terminal.completion_reference: terminal.confirm(value)
                    post = _call('native_client_validate_terminal_exit', {
                        'phase': 'post_wait', 'status': pre['status'], 'exit_code': await process.wait(),
                        'has_checkpoint_failure': rounds is not None and rounds.checkpoint is not None and rounds.checkpoint.failure is not None,
                        'has_progress_failure': rounds is not None and rounds.progress is not None and rounds.progress.failure is not None,
                        'has_preparation_failure': rounds is not None and rounds.preparation_failure is not None,
                        'has_tool_failure': tool_callbacks.failure is not None,
                    })
                    if not post['ok']:
                        cause = {'checkpoint': rounds.checkpoint.failure if rounds and rounds.checkpoint else None,
                                 'progress': rounds.progress.failure if rounds and rounds.progress else None,
                                 'preparation': rounds.preparation_failure if rounds else None,
                                 'tool': tool_callbacks.failure}[post['source']]
                        raise (NativeToolError if post['raise_class'] == 'NativeToolError' else NativeRoundError)(post['message']) from cause
                    return value
        except OSError as error:
            raise NativeProcessError('native process transport failed') from error
        finally:
            callback_cleanup_error = None
            if tool_callbacks is not None:
                try: await _joined(asyncio.create_task(tool_callbacks.close()))
                except BaseException as error:
                    logger.debug('native tool callback close failure handled: %s', type(error).__name__); callback_cleanup_error = error
                tool_failed = tool_callbacks.failure is not None
            if stop_watcher is not None:
                stop_watcher.cancel()
                try: await _joined(stop_watcher)
                except asyncio.CancelledError: pass
            if stop_subscription is not None: stop_subscription.close()
            try:
                if self._image is not None:
                    try: await _joined(self._image)
                    except Exception as diagnostic_error: logger.debug('run failure handled: %s', type(diagnostic_error).__name__)
                if process is None and spawn is not None: process = await _joined(spawn)
                if process is not None:
                    await _joined(asyncio.create_task(self._shutdown(process, rounds, terminal, text, approvals, tool_failed, model)))
                if model is not None:
                    primary = sys.exception()
                    try: await _joined(asyncio.create_task(model.abandon()))
                    except BaseException as cleanup_error:
                        if primary is None: raise
                        primary.add_note('native model cleanup failed: ' + type(cleanup_error).__name__)
                if rounds is not None: await _joined(asyncio.create_task(rounds.abandon()))
            finally:
                try:
                    if self._worker_pool is not None and process is not None:
                        await _joined(asyncio.create_task(self._worker_pool.release(
                            process, healthy=sys.exception() is None and callback_cleanup_error is None)))
                finally:
                    self._runs.pop(task).set_result(None)
            if callback_cleanup_error is not None:
                primary = sys.exception()
                if primary is None: raise callback_cleanup_error
                primary.add_note('native tool cleanup failed: ' + type(callback_cleanup_error).__name__)

    async def _close_owned(self) -> None:
        runs = list(self._runs.items())
        for task, _ in runs: task.cancel()
        if runs: await _joined(asyncio.gather(*(done for _, done in runs)))
        if self._image is not None:
            image, self._image = self._image, None
            if not image.cancelled():
                try: descriptor = await _joined(image)
                except Exception as diagnostic_error:
                    logger.debug('_close_owned failure handled: %s', type(diagnostic_error).__name__); return
                descriptor.close()

    async def close(self) -> None:
        self._bind_loop()
        if asyncio.current_task() in self._runs or asyncio.current_task() in self._tool_callbacks:
            raise NativeProcessError('native host callback cannot close its own client')
        self._closed = True
        if self._closing is None: self._closing = asyncio.create_task(self._close_owned())
        await _joined(self._closing)
