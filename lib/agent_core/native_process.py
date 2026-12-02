"""Thin native-agent host port: identity, sealed executable, stdio and joined exit.

Rust owns model rounds and task settlement. Composition supplies an authorized
frozen attempt configuration and admitted read-tool callbacks; this module owns
no routing, billing, repository, durable task or fallback Python model loop.
"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from functools import lru_cache

import hashlib
import json
import os as os
from pathlib import Path
import sys
import time
import threading
from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import Any, Protocol, cast

from lib.identity import PrincipalContext

from lib.log import get_logger

logger = get_logger(__name__)


from .native_binary import (
    NativeProcessError as NativeProcessError,
    NativeConfigurationError as NativeConfigurationError,
    _seal,
    _memfd as _memfd,
    _ADD_SEALS as _ADD_SEALS,
    _GET_SEALS as _GET_SEALS,
    _WRITE_SEAL as _WRITE_SEAL,
    _ALL_SEALS as _ALL_SEALS,
)


class _EncodedObjectFrame(bytes):
    """Immutable object bytes minted only after the client's bounded encoding.

    This records serialization provenance, never task or transport authority.
    Ordinary bytes retain the worker adapter's full parsing/encoding path.
    """
    __slots__ = ()

    def __new__(cls, *_args, **_kwargs):
        raise TypeError('native object frames require bounded client encoding')


class NativeToolError(NativeProcessError):
    pass


class NativePersistenceError(NativeProcessError):
    """Durability callback/acknowledgment failed; no terminal success inferred."""


class NativeRoundError(NativeProcessError):
    """Reservation/accounting callback failed; original cause is retained."""


def valid_ack_budget(profile):
    """Shared host/application admission: explicit null or positive u64 millis (Rust-backed)."""
    from lib.agent_core import _rust_bridge
    return bool(_rust_bridge.call('native_valid_ack_budget', {'profile': profile}))


@dataclass(frozen=True, slots=True)
class Budget:
    max_inflight: int  # Retired field; ignored for run admission.
    binary_bytes: int
    configuration_bytes: int
    frame_bytes: int
    shutdown_seconds: float

    def __post_init__(self) -> None:
        from lib.agent_core import _rust_bridge
        _rust_bridge.call(
            'native_validate_budget',
            {
                'binary_bytes': self.binary_bytes,
                'configuration_bytes': self.configuration_bytes,
                'frame_bytes': self.frame_bytes,
                'shutdown_seconds': self.shutdown_seconds,
            },
        )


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
    def arguments(self):
        return json.loads(self.arguments_json)

    @property
    def caller(self):
        return json.loads(self.caller_json)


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
        from lib.agent_core import _rust_bridge
        return str(
            _rust_bridge.call(
                'native_approval_proof',
                {
                    'name': value['name'],
                    'arguments': value['arguments'],
                    'caller': value.get('caller'),
                },
                strict=True,
            )
        ).encode('utf-8')

    async def handle(self, value, process):
        from lib.agent_core import _rust_bridge
        owner = self.client.principal.require_owner(context='native approval')
        proof = str(
            _rust_bridge.call(
                'native_validate_approval_request',
                {
                    'value': value,
                    'protocol_version': self.client.protocol_version,
                    'owner': owner,
                    'task_id': self.task_id,
                    'epoch': self.epoch,
                    'ordinal': self.ordinal,
                    'tools': self.tools,
                    'pending_call_ids': list(self.pending.keys()),
                    'pending_count': len(self.pending),
                    'pending_bytes': self.bytes,
                    'max_receipts': self.profile['receipts'],
                    'max_identity_bytes': self.profile['identity_bytes'],
                },
            )
        ).encode('utf-8')
        self.ordinal += 1
        cancelled, failure, decision = False, None, 'denied'
        request = ApprovalRequest(self.client.principal, self.task_id, value['request_id'],
            value['call_id'], value['name'], self.epoch,
            json.dumps(value['arguments'], allow_nan=False).encode(),
            json.dumps(value.get('caller'), allow_nan=False).encode(), asyncio.Event(),
            None if value['remaining_ms'] is None else value['remaining_ms']/1000)
        callback = None
        timeout = asyncio.timeout(request.remaining_seconds)
        try:
            callback = asyncio.create_task(self.policy.decide(request))
            try:
                async with timeout:
                    decision = await asyncio.shield(callback)
            except TimeoutError:
                if not timeout.expired():
                    raise
                request.cancelled.set()
                await _joined(callback)
                decision = 'denied'
            except asyncio.CancelledError:
                owner_task = asyncio.current_task()
                if callback.cancelled() and owner_task is not None and not owner_task.cancelling():
                    raise NativeProcessError('native approval policy cancelled itself')
                cancelled = True
                request.cancelled.set()
                async def stop():
                    process.stdin.write(self.client._encode({'version':self.client.protocol_version,
                        'type':'cancel'}, self.client.budget.frame_bytes))
                    await process.stdin.drain()
                await _joined(asyncio.create_task(stop()))
                decision = await _joined(callback)
            if not isinstance(decision, str) or decision not in self.AUTHORITIES | {'denied'}:
                raise TypeError('native approval requires a declared authority or denial')
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__)
            failure, self.failed, decision = error, True, 'failed'
        finally:
            if callback is not None and not callback.done():
                request.cancelled.set()
                await _joined(callback)
        if cancelled:
            decision = 'denied'
        if decision in self.AUTHORITIES:
            self.pending[value['call_id']] = proof
            self.bytes += len(proof)
        async def acknowledge():
            async with asyncio.timeout(self.client.budget.shutdown_seconds):
                process.stdin.write(self.client._encode({'version':self.client.protocol_version,
                    'type':'approval_decision','request_id':value['request_id'],'decision':decision},self.client.budget.frame_bytes))
                await process.stdin.drain()
        ack = asyncio.create_task(acknowledge())
        try:
            try:
                await asyncio.shield(ack)
            except asyncio.CancelledError:
                cancelled = True
                await _joined(ack)
        except Exception as error:
            if failure is None:
                raise NativeProcessError('native approval decision delivery failed') from error
        if failure is not None:
            raise NativeProcessError('native approval policy failed') from failure
        if cancelled:
            raise asyncio.CancelledError

    def consume(self, value):
        if self.tools[value['name']]['permission'] == 'read':
            if value.get('call_id') is not None:
                raise NativeProcessError('read tool carries an unexpected approval')
            return
        proof = self.pending.pop(value.get('call_id'), None)
        if proof is not None:
            self.bytes -= len(proof)
        if proof is None or self.proof(value) != proof:
            raise NativeProcessError('native tool has no exact unused host approval')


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
    """Call order of one settled response under concurrent native dispatch.

    Every call of the round starts at once (owner decision 2026-10-28). The
    response policy binds, once, the earlier model call IDs each call must
    wait for; the round acknowledgement carries it to the native scheduler.
    It grants no execution or approval authority.
    """

    __slots__ = ('_plan',)

    def __init__(self):
        self._plan: dict[str, list[str]] | None = None

    def bind(self, plan: Mapping[str, Sequence[str]]) -> None:
        from lib.agent_core import _rust_bridge
        if self._plan is not None:
            raise ValueError('native tool order is already bound')
        if not isinstance(plan, Mapping) or any(
            not isinstance(k, str) or isinstance(v, (str, bytes)) or not isinstance(v, Sequence)
            for k, v in plan.items()
        ):
            raise ValueError('native tool order maps call IDs to unique earlier call IDs')
        self._plan = _rust_bridge.call(
            'native_validate_tool_order',
            {'plan': {k: list(v) for k, v in plan.items()}},
        )

    @property
    def plan(self) -> dict[str, list[str]] | None:
        if self._plan is None:
            return None
        return {call: list(earlier) for call, earlier in self._plan.items()}


@dataclass(frozen=True, slots=True)
class RoundSettlement:
    request: RoundRequest
    evidence: Mapping[str, Any]
    cancelled: threading.Event | None = None
    # Present only for returned evidence under concurrent tool dispatch.
    tool_order: NativeToolOrder | None = None


class RoundPolicy(Protocol):
    async def reserve(self, request: RoundRequest) -> bool: ...
    async def settle(self, result: RoundSettlement) -> None: ...


@dataclass(frozen=True, slots=True)
class ProgressLimits:
    no_progress_rounds: int = 0
    nonretryable_failure_rounds: int = 0

    def __post_init__(self):
        from lib.agent_core import _rust_bridge
        _rust_bridge.call(
            'native_validate_progress_limits',
            {
                'no_progress_rounds': self.no_progress_rounds,
                'nonretryable_failure_rounds': self.nonretryable_failure_rounds,
            },
        )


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
        self.rounds, self.policy = rounds, policy
        self.last_round = -1
        self.failure = None

    async def handle(self, value, process, *, closing=False):
        from lib.agent_core import _rust_bridge
        rounds = self.rounds
        rounds.identity(value)
        _rust_bridge.call(
            'native_validate_progress_request',
            {
                'value': value,
                'has_pending_round': rounds.pending is not None,
                'settled_progress_ready': bool(rounds.settled_progress_ready),
                'next_round': rounds.next_round,
                'settled_round': rounds.settled_round,
                'last_progress_round': self.last_round,
            },
            sanitize=True,
        )
        self.last_round = value['round']
        signal = threading.Event()
        if closing:
            signal.set()
        request = ProgressRequest(rounds.client.principal, rounds.task_id, value['round'], value['tool_calls'], signal, rounds.settled_deadline)
        observation = dict(worldVersion='', evidenceIds=[], resultEvidenceComplete=False,
                           verification='', nonretryableFailureSignatures=[])
        accepted, cancelled = False, False
        if request.deadline_monotonic_ns is not None and time.monotonic_ns() >= request.deadline_monotonic_ns:
            return
        try:
            work = asyncio.create_task(self.policy.observe(request))
            try:
                at = (asyncio.get_running_loop().time() + max(0, request.deadline_monotonic_ns - time.monotonic_ns()) / 1e9
                      if request.deadline_monotonic_ns is not None else None)
                async with asyncio.timeout_at(at):
                    result = await asyncio.shield(work)
            except TimeoutError:
                signal.set()
                await _joined(work)
                raise
            except asyncio.CancelledError:
                cancelled = True
                signal.set()
                result = await _joined(work)
            candidate = _rust_bridge.call('native_validate_progress_observation', {'result': result}, sanitize=True)
            rounds.client._encode(dict(version=rounds.client.protocol_version, type='progress_decision',
                                      request_id=value['request_id'], accepted=not signal.is_set(), observation=candidate),
                                  rounds.client.budget.frame_bytes)
            observation, accepted = candidate, not signal.is_set()
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__)
            self.failure = error
        expired = request.deadline_monotonic_ns is not None and time.monotonic_ns() >= request.deadline_monotonic_ns
        if not expired:
            async def send_reply():
                async with asyncio.timeout(rounds.client.budget.shutdown_seconds):
                    await rounds.send(process, 'progress_decision', value['request_id'], accepted=accepted, observation=observation)
            reply = asyncio.create_task(send_reply())
            try:
                await asyncio.shield(reply)
            except asyncio.CancelledError:
                cancelled = True
                signal.set()
                await _joined(reply)
        if cancelled:
            raise asyncio.CancelledError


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
    from lib.agent_core import _rust_bridge
    return str(_rust_bridge.call('native_checkpoint_state_digest', {'state': state}, strict=True))


def reconciled_tool_observations(state: Mapping[str, Any], result) -> list[dict]:
    """Freeze exactly one observation per saved occurrence in original order (Rust-backed)."""
    from lib.agent_core import _rust_bridge
    return _rust_bridge.call('native_reconciled_tool_observations', {'state': state, 'result': result}, strict=True)


class _CheckpointControl:
    def __init__(self, rounds, policy, epoch):
        self.rounds, self.policy, self.epoch = rounds, policy, epoch
        self.policy: Any = policy
        from lib.agent_core.native_model_control import ModelControl
        self.model: ModelControl | None = None
        self.priced = False
        self.tree_usage = False
        self.actor_usage = False
        self.binding = policy.binding
        self.loaded = False
        self.suspended = False
        self.inflight = None
        self.failure = None
        self.pending_tools = getattr(policy, 'supports_pending_tools', False) is True
        self.pending_round = None
        self.recovery_digest = None

    def state_identity(self, state: object) -> None:
        from lib.agent_core import _rust_bridge
        owner = self.rounds.client.principal.require_owner(context='native checkpoint')
        subset = (
            {k: state[k] for k in ('format', 'owner_user_id', 'task_id', 'epoch', 'binding', 'next_round') if k in state}
            if isinstance(state, Mapping)
            else None
        )
        _rust_bridge.call(
            'native_validate_checkpoint_state_identity',
            {
                'state': subset,
                'owner': owner,
                'task_id': self.rounds.task_id,
                'epoch': self.epoch,
                'binding': self.binding,
            },
        )

    def account_identity(self, account):
        from lib.agent_core import _rust_bridge
        _rust_bridge.call(
            'native_validate_checkpoint_account_identity',
            {
                'account': dict(account) if isinstance(account, Mapping) else account,
                'actor_usage': self.actor_usage,
                'task_id': self.rounds.task_id,
            },
        )

    async def handle(self, value, process, *, closing=False):
        from lib.agent_core import _rust_bridge
        rounds = self.rounds
        if self.failure is not None:
            raise NativeProcessError('native checkpoint authority previously failed') from self.failure
        rounds.identity(value)
        action, number, state = value.get('action'), value['round'], value.get('state')
        _rust_bridge.call(
            'native_validate_checkpoint_frame',
            {
                'binding': value.get('binding'),
                'epoch': value.get('epoch'),
                'expected_binding': self.binding,
                'expected_epoch': self.epoch,
                'has_pending_round': rounds.pending is not None,
                'action': action,
                'round': number,
                'has_state': state is not None,
                'loaded': self.loaded,
                'inflight': self.inflight,
                'next_round': rounds.next_round,
                'pending_tools': self.pending_tools,
                'pending_round': self.pending_round,
                'settled_round': rounds.settled_round,
                'settled_progress_ready': bool(rounds.settled_progress_ready),
                'has_progress': rounds.progress is not None,
                'progress_last_round': rounds.progress.last_round if rounds.progress is not None else -1,
                'has_recovery_digest': self.recovery_digest is not None,
                'deadline_monotonic_ns': value.get('deadline_monotonic_ns'),
            },
            sanitize=True,
        )
        if action == 'load':
            self.loaded = True
        elif action == 'pending':
            self.state_identity(state)
            if state['next_round'] != number + 1 or state.get('tools_pending') is not True:
                raise NativeProcessError('native pending checkpoint round differs')
        elif action == 'reconcile':
            self.state_identity(state)
            if checkpoint_state_digest(state) != self.recovery_digest:
                raise NativeProcessError('native tool reconciliation changed its restored state')
        elif action == 'complete':
            self.state_identity(state)
            if state['next_round'] != number + 1 or 'tools_pending' in state:
                raise NativeProcessError('native checkpoint completion round differs')
        deadline = value.get('deadline_monotonic_ns')
        signal = threading.Event()
        if closing:
            signal.set()
        request = CheckpointRequest(rounds.client.principal, rounds.task_id, action, number,
                                    self.epoch, self.binding, signal, deadline, state)
        if deadline is not None and time.monotonic_ns() >= deadline:
            return
        accepted, cancelled, disposition, loaded = False, False, 'continue', None
        observations = None
        try:
            async def invoke():
                candidate = request
                if self.model is not None and action in {'pending', 'complete'}:
                    state = candidate.state
                    if state is None:
                        raise NativeProcessError('native completion requires checkpoint state')
                    from dataclasses import replace
                    if 'shared_model_account' in state or 'model_account' in state:
                        raise NativeProcessError('native completion cannot invent shared account state')
                    captured = await self.model.capture_checkpoint(request)
                    self.account_identity(captured)
                    if 'root_tokens' in captured and not self.tree_usage:
                        raise NativeProcessError('tree checkpoint requires explicit tree usage admission')
                    candidate = replace(request,state=dict(state,shared_model_account=captured))
                    if self.priced:
                        if 'host_fee_projection' in state:
                            raise NativeProcessError('native completion cannot invent fee state')
                        fees = rounds.policy.capture_fee_checkpoint(request,candidate.state)
                        if not isinstance(fees, Mapping):
                            raise NativeProcessError('native fee capture must return a mapping')
                        if fees.get('child_rounds') and not self.tree_usage:
                            raise NativeProcessError('child fee checkpoint requires tree usage admission')
                        candidate_state = candidate.state
                        if candidate_state is None:
                            raise NativeProcessError('native fee checkpoint requires state')
                        candidate = replace(candidate,state=dict(candidate_state,host_fee_projection=fees))
                    rounds.client._encode(dict(version=rounds.client.protocol_version,
                        type='checkpoint_decision',request_id=rounds.task_id+'-checkpoint-load-0',
                        accepted=True,disposition='continue',state=candidate.state),rounds.client.budget.frame_bytes)
                callback = getattr(self.policy, action, None)
                if not callable(callback):
                    raise NativeProcessError('native checkpoint callback is missing')
                result: Any = await cast(Callable[[CheckpointRequest], Awaitable[Any]], callback)(candidate)
                if action == 'load' and result is not None:
                    self.state_identity(result)
                    if 'tools_pending' in result and (result['tools_pending'] is not True or not self.pending_tools):
                        raise NativeProcessError('native pending recovery requires explicit reconciliation policy')
                if self.model is not None and action == 'load' and result is not None:
                    self.state_identity(result)
                    self.account_identity(result.get('shared_model_account'))
                    if (('root_tokens' in result.get('shared_model_account', {})
                            or result.get('host_fee_projection', {}).get('child_rounds')) and not self.tree_usage):
                        raise NativeProcessError('tree checkpoint restore requires explicit tree usage admission')
                    fee_commit = rounds.policy.prepare_fee_checkpoint_restore(request,result) if self.priced else None
                    if self.priced and not callable(fee_commit):
                        raise NativeProcessError('native fee restore requires a prepared commit')
                    await self.model.restore_checkpoint(request,result)
                    if fee_commit is not None and fee_commit() is not None:
                        raise NativeProcessError('native fee restore commit must return None')
                return result
            work = asyncio.create_task(invoke())
            try:
                at = (asyncio.get_running_loop().time() + max(0, deadline - time.monotonic_ns()) / 1e9 if deadline is not None else None)
                async with asyncio.timeout_at(at):
                    result = await asyncio.shield(work)
            except TimeoutError:
                signal.set(); await _joined(work); raise
            except asyncio.CancelledError:
                signal.set(); cancelled = True; result = await _joined(work)
            if action == 'load':
                if result is not None:
                    self.state_identity(result)
                    loaded = dict(result)
                    rounds.next_round = loaded['next_round']
                    if loaded.get('tools_pending') is True:
                        self.inflight = self.pending_round = loaded['next_round'] - 1
                        self.recovery_digest = checkpoint_state_digest(loaded)
                        rounds.settled_round = self.pending_round
                        rounds.settled_progress_ready = False
                        rounds.settled_deadline = deadline
            elif action == 'begin':
                if result is not None: raise TypeError('native checkpoint begin must return None')
                self.inflight = number
            elif action == 'pending':
                if result is not None: raise TypeError('native pending checkpoint must return None')
                self.pending_round = number
            elif action == 'reconcile':
                if state is None:
                    raise NativeProcessError('native tool reconciliation requires state')
                if checkpoint_state_digest(state) != self.recovery_digest:
                    raise NativeProcessError('native reconciler changed its restored state')
                observations = reconciled_tool_observations(state, result)
                self.recovery_digest = None
                rounds.settled_progress_ready = True
            else:
                if result not in {'continue', 'suspend'}: raise TypeError('native checkpoint disposition invalid')
                disposition = result
                self.inflight = None
                self.pending_round = None
            reply = dict(version=rounds.client.protocol_version, type='checkpoint_decision',
                         request_id=value['request_id'], accepted=not signal.is_set(), disposition=disposition,
                         **({'state': loaded} if loaded is not None else {}),
                         **({'tool_observations': observations} if observations is not None else {}))
            rounds.client._encode(reply, rounds.client.budget.frame_bytes)
            accepted = not signal.is_set()
            if action == "complete" and accepted:
                self.suspended = disposition == "suspend"
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__)
            self.failure = error
            loaded = None
            observations = None
            disposition = 'continue'
        if deadline is None or time.monotonic_ns() < deadline:
            async def send_reply():
                async with asyncio.timeout(rounds.client.budget.shutdown_seconds):
                    await rounds.send(process, 'checkpoint_decision', value['request_id'], accepted=accepted,
                                      disposition=disposition, **({'state': loaded} if loaded is not None else {}),
                                      **({'tool_observations': observations} if observations is not None else {}))
            reply_task = asyncio.create_task(send_reply())
            try: await asyncio.shield(reply_task)
            except asyncio.CancelledError:
                signal.set(); cancelled = True; await _joined(reply_task)
        if cancelled: raise asyncio.CancelledError


class _RoundControl:
    def __init__(self, client, policy, task_id, prepare_history=False, preparation_bytes=None, progress_policy=None, checkpoint_policy=None, epoch=None, prepare_tools=False, concurrent_tools=False):
        self.client = client
        self.policy = policy
        self.task_id = task_id
        self.concurrent_tools = concurrent_tools
        self.pending = None
        self.attempted = False
        self.next_round = 0
        self.settled_round = None
        self.settled_deadline = None
        self.settled_progress_ready = False
        self.progress = _ProgressControl(self, progress_policy) if progress_policy is not None else None
        self.checkpoint = _CheckpointControl(self, checkpoint_policy, epoch) if checkpoint_policy is not None else None
        self.preparation_failure = None
        self.prepare_history = prepare_history
        self.prepare_tools = prepare_tools
        self.preparation_bytes = preparation_bytes or client.budget.frame_bytes

    async def acknowledge(self, process, request_id, accepted, **values):
        """Bound transport ACK independently of joined policy callback lifetime."""
        async with asyncio.timeout(self.client.budget.shutdown_seconds):
            await self.send(process, "round_ack", request_id, accepted=accepted, **values)

    async def send(self, process, kind, request_id, **values):
        process.stdin.write(
            self.client._encode(
                {
                    "version": self.client.protocol_version,
                    "type": kind,
                    "request_id": request_id,
                    **values,
                },
                self.client.budget.frame_bytes,
            )
        )
        await process.stdin.drain()

    def identity(self, value):
        from lib.agent_core import _rust_bridge
        owner = self.client.principal.require_owner(context='native round policy')
        subset = {k: value[k] for k in ('version', 'owner_user_id', 'task_id', 'round', 'request_id') if k in value}
        _rust_bridge.call(
            'native_validate_round_identity',
            {
                'value': subset,
                'protocol_version': self.client.protocol_version,
                'owner': owner,
                'task_id': self.task_id,
            },
        )

    async def handle(self, value, process, *, closing=False):
        self.identity(value)
        if value['type'] == 'checkpoint_request':
            if self.checkpoint is None: raise NativeProcessError('native checkpoint policy missing')
            return await self.checkpoint.handle(value, process, closing=closing)
        if value['type'] == 'progress_request':
            if self.progress is None:
                raise NativeProcessError('native progress policy missing')
            return await self.progress.handle(value, process, closing=closing)
        if value["type"] == "round_request":
            from lib.agent_core import _rust_bridge
            msgs = value.get('messages')
            req_meta = {k: value[k] for k in ('history_messages', 'round', 'deadline_monotonic_ns') if k in value}
            if 'messages' in value:
                req_meta['messages'] = [{} if isinstance(r, dict) else None for r in msgs] if isinstance(msgs, list) else msgs
            _rust_bridge.call(
                'native_validate_round_request',
                {'value': req_meta, 'has_pending': self.pending is not None, 'next_round': self.next_round, 'prepare_history': self.prepare_history},
                sanitize=True,
            )
            deadline = value.get('deadline_monotonic_ns')
            messages = msgs
            request = RoundRequest(
                self.client.principal, self.task_id, value["request_id"],
                value["round"], value["history_messages"], messages, deadline,
            )
            self.next_round += 1
            cancelled = False
            approved = False
            prepared = None
            prepared_tools = None
            if not closing:
                if self.prepare_history:
                    try:
                        preparation = asyncio.create_task(self.policy.prepare(request))
                        try:
                            prepared = await asyncio.shield(preparation)
                        except asyncio.CancelledError:
                            preparation.cancel()
                            try:
                                await _joined(preparation)
                            except asyncio.CancelledError:
                                pass  # Joined callback acknowledged cancellation.
                            raise
                        if self.prepare_tools:
                            if not isinstance(prepared, RoundPreparation) or not isinstance(prepared.wire_tools,list) or any(not isinstance(tool,dict) for tool in prepared.wire_tools):
                                raise TypeError('native tool preparation must return canonical history and tools')
                            prepared_tools,prepared=prepared.wire_tools,prepared.messages
                        if not isinstance(prepared, list) or any(not isinstance(row, dict) for row in prepared):
                            raise TypeError('native preparation must return canonical messages')
                        # Certify the complete reply before acquiring a reservation.
                        self.client._encode({'version': self.client.protocol_version,
                            'type': 'round_decision', 'request_id': value['request_id'],
                            'approved': True, 'messages': prepared,
                            **({'wire_tools':prepared_tools} if self.prepare_tools else {})}, self.preparation_bytes)
                        request = RoundRequest(request.principal, request.task_id, request.request_id,
                                               request.round, len(prepared), prepared, request.deadline_monotonic_ns)
                    except Exception as error:
                        # Finish the native failure/terminal boundary before raising
                        # the host cause; cleanup Stop must not relabel this as abort.
                        self.preparation_failure = error
                        if deadline is not None and time.monotonic_ns() >= deadline:
                            # Native deadline already owns terminalization; its input
                            # carrier now accepts terminal ACK, not the old decision.
                            return
                        await self.send(process, 'round_decision', value['request_id'],
                                        approved=False, preparation_failed=True)
                        return
                try:
                    reserve = asyncio.create_task(self.policy.reserve(request))
                    try:
                        approved = await asyncio.shield(reserve)
                    except asyncio.CancelledError:
                        cancelled = True
                        approved = await _joined(reserve)
                except Exception as error:
                    raise NativeRoundError(
                        "native round reservation callback failed"
                    ) from error
            if type(approved) is not bool:
                raise NativeRoundError("native round admission must return bool")
            if approved:
                self.pending = request
                self.attempted = False
            if cancelled:
                # No decision was published: native exit produces Abandoned evidence.
                raise asyncio.CancelledError
            await self.send(
                process, "round_decision", value["request_id"], approved=approved,
                **({'messages': prepared} if self.prepare_history and approved else {}),
                **({'wire_tools':prepared_tools} if self.prepare_tools and approved else {}),
            )
            return
        from lib.agent_core import _rust_bridge
        request = self.pending
        ev_raw = value.get("evidence")
        _rust_bridge.call(
            'native_validate_round_settlement',
            {
                'value': {
                    'request_id': value.get('request_id'),
                    'round': value.get('round'),
                    'evidence': {'kind': ev_raw.get('kind')} if isinstance(ev_raw, dict) else ev_raw,
                },
                'pending_request_id': request.request_id if request is not None else None,
                'pending_round': request.round if request is not None else None,
            },
            sanitize=True,
        )
        assert request is not None
        evidence = value["evidence"]
        self.attempted = True
        cancelled = False
        settlement_cancelled = threading.Event()
        if closing:
            settlement_cancelled.set()
        order = (NativeToolOrder() if self.concurrent_tools and evidence['kind'] == 'returned'
                 else None)
        try:
            try:
                settle = asyncio.create_task(
                    self.policy.settle(RoundSettlement(request, evidence, settlement_cancelled, order))
                )
                try:
                    result = await asyncio.shield(settle)
                except asyncio.CancelledError:
                    cancelled = True
                    settlement_cancelled.set()
                    result = await _joined(settle)
                if result is not None:
                    raise TypeError("native settlement callback must return None")
                if order is not None and order.plan is None:
                    raise TypeError('concurrent native dispatch requires the settled call order')
            except Exception as error:
                try:
                    await self.acknowledge(process, value["request_id"], False)
                except (OSError, TimeoutError):
                    pass
                raise NativeRoundError(
                    "native round settlement callback failed"
                ) from error
            ack = asyncio.create_task(self.acknowledge(
                process, value["request_id"], True,
                **({'tool_order': order.plan} if order is not None else {})))
            try:
                await asyncio.shield(ack)
            except asyncio.CancelledError:
                cancelled = True
                await _joined(ack)
            self.settled_progress_ready = evidence.get("kind") == "returned" and evidence.get("provider_state") == "provider_finished"
            self.settled_round = request.round
            self.settled_deadline = request.deadline_monotonic_ns
        finally:
            self.pending = None
        if cancelled:
            raise asyncio.CancelledError

    async def abandon(self):
        if self.pending is not None and not self.attempted:
            request = self.pending
            self.attempted = True
            try:
                result = await self.policy.settle(
                    RoundSettlement(request, {"kind": "abandoned"})
                )
                if result is not None:
                    raise TypeError("native settlement callback must return None")
            except Exception as error:
                raise NativeRoundError(
                    "native abandoned settlement callback failed"
                ) from error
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
    def event(self) -> dict:
        return json.loads(self.event_json)

    @property
    def receipt(self) -> dict:
        return json.loads(self.receipt_json)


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
        from lib.agent_core import _rust_bridge
        owner = self.client.principal.require_owner(context='native text')
        res = _rust_bridge.call(
            'native_validate_text_delta',
            {
                'value': value,
                'protocol_version': self.client.protocol_version,
                'owner': owner,
                'task_id': self.task_id,
                'last_sequence': self.sequence,
                'accumulated_bytes': self.bytes,
                'byte_limit': self.limit,
            },
        )
        sequence = int(res['sequence'])
        self.bytes = int(res['bytes'])
        self.sequence = sequence
        text = value['text']
        cancelled, failure = False, None
        if not self.failed:
            try:
                callback = asyncio.create_task(self.callback(TextDelta(
                    self.client.principal, self.task_id, sequence, value['channel'], text)))
                try:
                    result = await asyncio.shield(callback)
                except asyncio.CancelledError:
                    cancelled = True
                    result = await _joined(callback)
                if result is not None:
                    raise TypeError('native text callback must return None')
            except Exception as error:
                logger.debug('handle failure handled: %s', type(error).__name__)
                failure, self.failed = error, True
        async def acknowledge():
            async with asyncio.timeout(self.client.budget.shutdown_seconds):
                process.stdin.write(self.client._encode({
                    'version': self.client.protocol_version, 'type': 'text_ack',
                    'request_id': value['request_id'], 'accepted': not self.failed,
                }, self.client.budget.frame_bytes))
                await process.stdin.drain()
        ack = asyncio.create_task(acknowledge())
        try:
            try:
                await asyncio.shield(ack)
            except asyncio.CancelledError:
                cancelled = True
                await _joined(ack)
        except Exception as error:
            if failure is None:
                raise NativeProcessError('native text ACK failed') from error
        if failure is not None:
            raise NativeProcessError('native text callback failed') from failure
        if cancelled:
            raise asyncio.CancelledError


def validate_usage_summary(summary):
    """Validate the selected additive projection via pure-Rust."""
    from lib.agent_core import _rust_bridge
    return _rust_bridge.call('native_validate_usage_summary', {'summary': summary})


class _TerminalControl:
    def __init__(self, client, policy, task_id, profile, checkpoint=None):
        self.client, self.policy, self.task_id = client, policy, task_id
        self.checkpoint = checkpoint
        self.checkpoint_sealed = False
        self.operation = profile["operation_id"]
        self.limit = profile["attempts"]
        self.usage_summary = profile.get("usage_summary", False)
        self.completion_reference = profile.get("completion_reference", False)
        self.retry_reference = profile.get("retry_reference", False)
        self.retry_ready = False
        self.frozen_status = None
        self.ordinal = 0
        self.frozen = None
        self.accepted = False

    def encode(self, value):
        return self.client._encode(value, self.client.budget.frame_bytes)

    def _check_checkpoint_disposition(self, suspended, status):
        from lib.agent_core import _rust_bridge
        _rust_bridge.call(
            'native_validate_checkpoint_disposition',
            {
                'has_checkpoint': self.checkpoint is not None,
                'checkpoint_suspended': bool(self.checkpoint.suspended) if self.checkpoint is not None else False,
                'suspended': suspended,
                'status': status if isinstance(status, str) else None,
            },
            sanitize=True,
        )

    async def handle(self, value, process):
        from lib.agent_core import _rust_bridge
        owner = self.client.principal.require_owner(context="native persistence")
        _rust_bridge.call(
            'native_validate_terminal_frame',
            {
                'frame': {
                    'version': value.get('version'),
                    'owner_user_id': value.get('owner_user_id'),
                    'task_id': value.get('task_id'),
                    'request_id': value.get('request_id'),
                    'attempt': value.get('attempt'),
                    'type': value.get('type'),
                    'event': {} if isinstance(value.get('event'), dict) else value.get('event'),
                    'receipt': {} if isinstance(value.get('receipt'), dict) else value.get('receipt'),
                },
                'protocol_version': self.client.protocol_version,
                'owner': owner,
                'task_id': self.task_id,
                'operation': self.operation,
                'ordinal': self.ordinal,
                'limit': self.limit,
                'accepted': self.accepted,
            },
            sanitize=True,
        )
        if value.get('type')=='terminal_retry':
            from lib.agent_core import _rust_bridge
            if (not self.retry_reference or not self.retry_ready or self.frozen is None
                    or not _rust_bridge.call('native_validate_terminal_retry_schema', {'frame': value})
                    or value.get('status')!=self.frozen_status):
                raise NativePersistenceError('native terminal retry reference differs')
            event,receipt,suspended,summary_json=self.frozen
            self._check_checkpoint_disposition(suspended,self.frozen_status)
        else:
            if self.retry_reference and self.ordinal>0:
                raise NativePersistenceError('selected terminal retry reference missing')
            suspended = value.get("checkpoint_suspended")
            self._check_checkpoint_disposition(suspended,value['event'].get('status'))
            summary = value.get("usage_summary")
            expected_summary = self.usage_summary and value["event"].get("status") == "done"
            if (expected_summary and not isinstance(summary, dict)) or (not expected_summary and "usage_summary" in value):
                raise NativePersistenceError("native terminal usage projection selection differs")
            if expected_summary:
                try:
                    validate_usage_summary(summary)
                except ValueError as error:
                    raise NativePersistenceError('native terminal usage projection invalid') from error
            summary_json = self.encode(summary) if expected_summary else None
            event, receipt = self.encode(value["event"]), self.encode(value["receipt"])
            if self.frozen is not None and self.frozen != (event, receipt, suspended, summary_json):
                raise NativePersistenceError(
                    "native persistence retry changed frozen candidate"
                )
            self.frozen = event, receipt, suspended, summary_json
            self.frozen_status = value['event'].get('status')

        self.retry_ready = False
        self.ordinal += 1
        request = TerminalRequest(
            self.client.principal,
            self.task_id,
            self.operation,
            self.ordinal,
            event,
            receipt,
            summary_json,
        )
        cancelled = False
        decision = "rejected"
        failure = None
        signal = threading.Event()
        async def persist():
            if self.checkpoint is not None and not self.checkpoint_sealed:
                checkpoint_request = CheckpointTerminalRequest(
                    self.client.principal, self.task_id, self.checkpoint.epoch,
                    self.checkpoint.binding, request, suspended, signal,
                )
                sealed = await self.checkpoint.policy.seal(checkpoint_request)
                if type(sealed) is not str or sealed not in {"accepted", "retry", "rejected"}:
                    raise TypeError("native checkpoint seal requires accepted/retry/rejected")
                if sealed != "accepted":
                    return sealed
                self.checkpoint_sealed = True
            return await self.policy.persist(request)
        try:
            callback = asyncio.create_task(persist())
            try:
                decision = await asyncio.shield(callback)
            except asyncio.CancelledError:
                cancelled = True
                signal.set()
                decision = await _joined(callback)
            if type(decision) is not str or decision not in {
                "accepted",
                "retry",
                "rejected",
            }:
                raise TypeError("native persistence requires accepted/retry/rejected")
            if decision == "retry" and self.ordinal >= self.limit:
                raise NativePersistenceError("native persistence retry bound exhausted")
        except Exception as error:
            logger.debug('handle failure handled: %s', type(error).__name__)
            failure = error

        async def acknowledge():
            async with asyncio.timeout(self.client.budget.shutdown_seconds):
                process.stdin.write(
                    self.encode(
                        dict(
                            version=self.client.protocol_version,
                            type="terminal_ack",
                            request_id=self.operation,
                            attempt=self.ordinal,
                            accepted=decision == "accepted" and failure is None,
                            retry=decision == "retry" and failure is None,
                        )
                    )
                )
                await process.stdin.drain()

        ack = asyncio.create_task(acknowledge())
        try:
            try:
                await asyncio.shield(ack)
            except asyncio.CancelledError:
                cancelled = True
                await _joined(ack)
        except OSError as error:
            raise NativePersistenceError(
                "native persistence ACK transport failed"
            ) from error
        self.accepted = decision == "accepted" and failure is None
        self.retry_ready = decision == "retry" and failure is None
        if failure is not None:
            raise NativePersistenceError(
                "native persistence callback failed"
            ) from failure
        if decision == "rejected":
            raise NativePersistenceError("native persistence was rejected")
        if cancelled:
            raise asyncio.CancelledError

    def resolve_reference(self, frame):
        from lib.agent_core import _rust_bridge
        if (not self.completion_reference or not self.accepted or self.frozen is None
                or not _rust_bridge.call('native_validate_terminal_committed_schema', {'frame': frame})
                or frame['version'] != self.client.protocol_version
                or frame['owner_user_id'] != self.client.principal.require_owner(context='terminal reference')
                or frame['task_id'] != self.task_id or frame['request_id'] != self.operation
                or frame['attempt'] != self.ordinal):
            raise NativePersistenceError('native terminal reference authority differs')
        event = json.loads(self.frozen[0])
        if frame['status'] != event.get('status') or event.get('type') != frame['status']:
            raise NativePersistenceError('native terminal reference outcome differs')
        return event

    def confirm(self, event):
        if (
            not self.accepted
            or self.frozen is None
            or self.encode(event) != self.frozen[0]
        ):
            raise NativePersistenceError(
                "native terminal preceded or differs from persisted candidate"
            )


def validate_model_content(content):
    """Validate declared canonical text/image blocks via pure-Rust."""
    from lib.agent_core import _rust_bridge
    return _rust_bridge.call('native_validate_model_content', {'content': content})


ToolCallback = Callable[[ToolRequest], Awaitable[str | list[dict]]]




async def _joined(task):
    """Repeated cancellation cannot abandon a started acquisition/cleanup."""
    # Some owners supply a lazy coroutine (notably asyncio.to_thread). Create
    # its one task before shielding; cancellation must observe that same future
    # rather than access coroutine.done() or start the awaitable a second time.
    task = asyncio.ensure_future(task)
    while True:
        try:
            return await asyncio.shield(task)
        except asyncio.CancelledError:
            if task.done():
                return task.result()


class NativeProcessClient:
    """One-loop bounded host adapter for a separately verified native artifact.

    Hash and protocol identity come from a trusted installed archive manifest,
    never model configuration. Tool callbacks must quiesce when cancelled.
    """

    def __init__(
        self,
        *,
        binary: Path,
        sha256: str,
        protocol_version: str,
        principal: PrincipalContext,
        budget: Budget,
    ) -> None:
        from lib.agent_core import _rust_bridge
        if not isinstance(principal, PrincipalContext):
            raise NativeConfigurationError("native host requires an explicit principal")
        principal.require_owner(context="native process client")
        _rust_bridge.call(
            'native_validate_client_init',
            {
                'platform': sys.platform,
                'binary_is_abs': isinstance(binary, Path) and binary.is_absolute(),
                'sha256': sha256,
                'protocol_version': protocol_version,
            },
            sanitize=True,
        )
        if not isinstance(budget, Budget):
            raise NativeConfigurationError("native host requires an explicit budget")
        self.principal = principal
        self.budget = budget
        self.binary = binary
        self.sha256 = sha256
        self.protocol_version = protocol_version
        self._loop = None
        self._runs: dict[asyncio.Task, asyncio.Future] = {}
        self._tool_callbacks: set[asyncio.Task] = set()
        self._image: asyncio.Task | None = None
        self._closing: asyncio.Task | None = None
        self._closed = False
        self._archive_version = None
        from lib.agent_core.native_image import _NativeImage
        self._shared_image: _NativeImage | None = None
        self._worker_pool = None

    @classmethod
    def from_archive(cls, *, archive: Path, sha256: str, application_version: str, principal: PrincipalContext, budget: Budget):
        """Create a lazy client from a caller-pinned release; no install or download."""
        if not isinstance(application_version,str) or not application_version:
            raise NativeConfigurationError("native archive application version is required")
        from lib.agent_core.native_content_contract import NATIVE_STDIO_CONTRACT
        client=cls(binary=archive,sha256=sha256,protocol_version=NATIVE_STDIO_CONTRACT,principal=principal,budget=budget)
        client._archive_version=application_version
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
        client = cls(binary=image.binary, sha256=image.sha256,
            protocol_version=NATIVE_STDIO_CONTRACT, principal=principal, budget=budget)
        client._shared_image = image
        return client

    @property
    def active_runs(self) -> int:
        return len(self._runs)

    def _bind_loop(self) -> None:
        loop = asyncio.get_running_loop()
        if self._loop is not None and self._loop is not loop:
            raise NativeProcessError("native host client belongs to another event loop")
        self._loop = loop

    def _encode(self, value: Any, limit: int) -> bytes:
        # Bound structure before the encoder can allocate a huge single string.
        stack = [iter((value,))]
        lower_bytes = 0
        while stack:
            try:
                item = next(stack[-1])
            except StopIteration:
                stack.pop()
                continue
            lower_bytes += 1
            if isinstance(item, str):
                lower_bytes += len(item)
            elif type(item) is int:
                lower_bytes += max(0, (item.bit_length() - 1) // 4 - 1)
            if lower_bytes > limit or len(stack) > 128:
                raise NativeConfigurationError(
                    "native frame structure exceeded its budget"
                )
            if type(item) is int and item.bit_length() > limit * 4:
                raise NativeConfigurationError(
                    "native frame integer exceeded its budget"
                )
            if isinstance(item, str) and len(item) > limit:
                raise NativeConfigurationError(
                    "native frame string exceeded its budget"
                )
            if isinstance(item, dict):

                def fields(document):
                    for key, child in document.items():
                        yield key
                        yield child

                stack.append(fields(item))
            elif isinstance(item, (list, tuple)):
                stack.append(iter(item))
        try:
            raw = json.dumps(
                value, ensure_ascii=False, allow_nan=False, separators=(",", ":")
            ).encode("utf-8")
        except (ValueError, TypeError, UnicodeError) as error:
            raise NativeConfigurationError("native frame cannot be encoded") from error
        if len(raw) > limit:
            raise NativeConfigurationError("native frame byte budget exceeded")
        if isinstance(value, dict):
            return bytes.__new__(_EncodedObjectFrame, raw + b"\n")
        return raw + b"\n"

    async def _shutdown(
        self, process: asyncio.subprocess.Process, rounds=None, terminal=None, text=None, approvals=None, tool_failed=False, model=None
    ) -> None:
        async def discard() -> None:
            count = 0
            while True:
                if rounds is None and terminal is None and text is None and approvals is None and model is None:
                    if process.stdout is None:
                        raise NativeProcessError('native shutdown output is unavailable')
                    chunk = await process.stdout.read(4096)
                else:
                    if process.stdout is None:
                        raise NativeProcessError('native shutdown output is unavailable')
                    chunk = await process.stdout.readline()
                if not chunk:
                    return
                count += len(chunk)
                # Optional round limits make total text bytes optional too.
                # Per-frame admission and the joined shutdown deadline still
                # bound this streaming drain without retaining output history.
                text_limit = text.limit if text is not None else 0
                close_bytes = None if text_limit is None else self.budget.frame_bytes * (1 + text_limit)
                if close_bytes is not None and count > close_bytes:
                    raise NativeProcessError(
                        "native shutdown output exceeded its budget"
                    )
                if rounds is not None or terminal is not None or text is not None or approvals is not None:
                    try:
                        value = json.loads(chunk)
                    except ValueError as error:
                        raise NativeProcessError(
                            "native shutdown protocol failed"
                        ) from error
                    if isinstance(value,dict) and value.get('type') == 'model_request':
                        if model is None:
                            raise NativeProcessError('missing model policy during close')
                        await model.handle(value,process,closing=True)
                    elif isinstance(value, dict) and value.get('type') == 'approval_request':
                        if approvals is None:
                            raise NativeProcessError('missing approval policy during close')
                        await approvals.handle(value, process)
                    elif isinstance(value, dict) and value.get('type') == 'text_delta':
                        if text is None:
                            raise NativeProcessError('missing text consumer during close')
                        await text.handle(value, process)
                    elif isinstance(value, dict) and value.get("type") in {
                        "round_request",
                        "round_settled",
                        "progress_request",
                        "checkpoint_request",
                    }:
                        if rounds is None:
                            raise NativeProcessError(
                                "missing round policy during close"
                            )
                        await rounds.handle(value, process, closing=True)
                    elif (
                        isinstance(value, dict)
                        and value.get("type") in {"terminal_request","terminal_retry"}
                    ):
                        if terminal is None:
                            raise NativePersistenceError(
                                "missing persistence policy during close"
                            )
                        await terminal.handle(value, process)
                    elif isinstance(value,dict) and value.get('type') == 'terminal_committed':
                        if terminal is None:
                            raise NativePersistenceError('missing terminal reference policy during close')
                        terminal.resolve_reference(value)

        drain = asyncio.create_task(discard())
        try:
            async with asyncio.timeout(self.budget.shutdown_seconds):
                if process.returncode is None and process.stdin is not None and not (
                        tool_failed or (text is not None and text.failed) or (approvals is not None and approvals.failed)):
                    try:
                        process.stdin.write(
                            self._encode(
                                {"version": self.protocol_version, "type": "cancel"},
                                self.budget.frame_bytes,
                            )
                        )
                        await process.stdin.drain()
                    except (BrokenPipeError, ConnectionResetError):
                        pass
                    if rounds is None and terminal is None and text is None and approvals is None and model is None:
                        process.stdin.close()
                await process.wait()
                await drain
        except (TimeoutError, NativeProcessError, OSError, ValueError):
            if process.returncode is None:
                process.kill()
            await process.wait()
        finally:
            drain.cancel()
            await asyncio.gather(drain, return_exceptions=True)
            if process.stdin is not None:
                process.stdin.close()

    async def run(
        self,
        configuration: Mapping[str, Any],
        *,
        callbacks: Mapping[str, ToolCallback],
        working_directory: Path,
        round_policy: RoundPolicy | None = None,
        progress_policy: ProgressPolicy | None = None,
        checkpoint_policy: CheckpointPolicy | None = None,
        terminal_policy: TerminalPolicy | None = None,
        on_text: Callable[[TextDelta], Awaitable[None]] | None = None,
        approval_policy: ApprovalPolicy | None = None,
        model_policy=None,
        stop_signal=None,
    ) -> dict:
        self._bind_loop()
        if stop_signal is not None:
            from lib.agent_core.abort_signal import AbortSignal
            if not isinstance(stop_signal,AbortSignal):raise NativeConfigurationError('native stop requires an owned notification signal')
        if self._closed:
            raise NativeProcessError("native host client is closed")
        if (
            not isinstance(working_directory, Path)
            or not working_directory.is_absolute()
        ):
            raise NativeConfigurationError("native working directory must be absolute")
        from lib.agent_core import _rust_bridge
        config = dict(configuration)
        owner = self.principal.require_owner(context="native process run")
        handlers = dict(callbacks)
        _CFG_KEYS = (
            'owner_user_id', 'version', 'type', 'tool_feedback', 'tools',
            'parallel_tool_names', 'task_id', 'approval_control', 'epoch',
            'output_bytes', 'rounds', 'text_progress', 'round_preparation',
            'round_preparation_bytes', 'round_control', 'concurrent_tool_dispatch',
            'tool_sibling_control', 'progress_control', 'no_progress_rounds',
            'nonretryable_failure_rounds', 'checkpoint_control', 'checkpoint_binding',
            'checkpoint_pending_tools', 'model_control', 'model_counter',
            'token_admission', 'wire_tool_preparation', 'wire_tools',
            'checkpoint_shared_account', 'checkpoint_fee_projection',
            'checkpoint_fee_executor_origins', 'checkpoint_tree_usage',
            'checkpoint_actor_account', 'checkpoint_fee_payer_origins',
            'terminal_persistence', 'checkpoint_terminal_fence',
        )
        cfg_meta: dict[str, Any] = {k: config[k] for k in _CFG_KEYS if k in config}
        if 'template' in config:
            tpl = config['template']
            cfg_meta['template'] = {'model': tpl.get('model')} if isinstance(tpl, dict) else tpl
        if 'wire_tools' in cfg_meta:
            cfg_meta['wire_tools'] = True  # only presence is checked by validator
        progress_limits = getattr(progress_policy, 'limits', None) if progress_policy is not None else None
        progress_valid = isinstance(progress_limits, ProgressLimits) and callable(getattr(progress_policy, 'observe', None))
        validated = _rust_bridge.call(
            'native_validate_run_configuration',
            {
                'config': cfg_meta,
                'protocol_version': self.protocol_version,
                'owner_user_id': owner,
                'frame_bytes': self.budget.frame_bytes,
                'handler_names': list(handlers.keys()),
                'handlers_callable': all(callable(h) for h in handlers.values()),
                'has_approval_policy': approval_policy is not None,
                'approval_decide_callable': callable(getattr(approval_policy, 'decide', None)),
                'has_on_text': on_text is not None,
                'on_text_callable': callable(on_text),
                'has_round_policy': round_policy is not None,
                'round_reserve_settle_callable': all(callable(getattr(round_policy, n, None)) for n in ('reserve', 'settle')),
                'round_prepare_callable': callable(getattr(round_policy, 'prepare', None)),
                'has_progress_policy': progress_policy is not None,
                'progress_policy_valid': progress_valid,
                'progress_no_progress_rounds': progress_limits.no_progress_rounds if progress_valid and progress_limits else 0,
                'progress_nonretryable_failure_rounds': progress_limits.nonretryable_failure_rounds if progress_valid and progress_limits else 0,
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
            },
        )
        norm_meta = validated['config']
        for k in (
            'tool_result_join', 'text_progress', 'round_preparation',
            'round_preparation_bytes', 'round_control', 'progress_control',
            'no_progress_rounds', 'nonretryable_failure_rounds', 'checkpoint_control',
            'checkpoint_binding', 'checkpoint_frame_bytes', 'checkpoint_pending_tools',
            'checkpoint_fee_projection', 'checkpoint_fee_executor_origins',
            'checkpoint_fee_payer_origins', 'checkpoint_terminal_fence',
        ):
            if k in norm_meta:
                config[k] = norm_meta[k]
            elif k == 'checkpoint_pending_tools':
                config.pop(k, None)
        task_id = str(validated['task_id'])
        tools = config['tools']
        parallel_names = config.get('parallel_tool_names', [])
        concurrent = bool(validated['concurrent'])
        approvals = (
            _ApprovalControl(self, approval_policy, task_id, config['epoch'], tools, config['approval_control'])
            if approval_policy is not None
            else None
        )
        text = _TextControl(self, on_text, task_id, validated['text_limit']) if on_text is not None else None
        model = None
        if model_policy is not None:
            from lib.agent_core.native_model_control import ModelControl
            model = ModelControl(
                self,
                model_policy,
                task_id,
                pricing=bool(validated['pricing']),
                unbounded_ack=bool(validated['unbounded_ack']),
            )
            if validated['counter_policy'] is not None:
                model.counter_policy = validated['counter_policy']
        rounds = (
            _RoundControl(
                self,
                round_policy,
                task_id,
                config.get('round_preparation') is True,
                config.get('round_preparation_bytes'),
                progress_policy,
                checkpoint_policy,
                config.get('epoch'),
                config.get('wire_tool_preparation') is True,
                concurrent,
            )
            if round_policy is not None
            else None
        )
        if rounds is not None and rounds.checkpoint is not None:
            if validated['ckpt_has_model']:
                rounds.checkpoint.model = model
            rounds.checkpoint.priced = bool(validated['ckpt_priced'])
            rounds.checkpoint.tree_usage = bool(validated['ckpt_tree_usage'])
            rounds.checkpoint.actor_usage = bool(validated['ckpt_actor_usage'])
        terminal = (
            _TerminalControl(
                self,
                terminal_policy,
                task_id,
                config['terminal_persistence'],
                rounds.checkpoint if rounds is not None else None,
            )
            if terminal_policy is not None
            else None
        )
        raw = self._encode(config, self.budget.configuration_bytes)
        task = asyncio.current_task()
        tool_failed = False
        if task in self._runs:
            raise NativeProcessError("native host runs cannot reenter the same task")
        if task is None:
            raise NativeProcessError("native run requires an owning async task")
        self._runs[task] = asyncio.get_running_loop().create_future()
        process = None
        spawn = None
        stop_subscription: Any = stop_signal.subscribe_async() if stop_signal is not None else None
        stop_watcher = None
        tool_callbacks = None
        try:
            if self._image is None:

                async def load_image():
                    if self._shared_image is not None:
                        return await self._shared_image.duplicate(self.budget.binary_bytes)
                    if self._archive_version is None:
                        worker = asyncio.get_running_loop().run_in_executor(
                            None, _seal, self.binary, self.sha256, self.budget.binary_bytes)
                    else:
                        from lib.agent_core.native_artifact import seal_archive
                        worker = asyncio.get_running_loop().run_in_executor(None, seal_archive,
                            self.binary,self.sha256,self._archive_version,self.budget.binary_bytes,
                            self.budget.shutdown_seconds,self.budget.frame_bytes)
                    return await _joined(worker)

                self._image = asyncio.create_task(load_image())
            image = await asyncio.shield(self._image)
            spawn = asyncio.create_task(
                self._worker_pool.acquire(principal=self.principal,budget=self.budget,working_directory=working_directory)
                if self._worker_pool is not None else asyncio.create_subprocess_exec(
                    f"/proc/self/fd/{image.fileno()}",
                    "run-http-agent",
                    str(self.budget.configuration_bytes),
                    pass_fds=(image.fileno(),),
                    cwd=working_directory,
                    env={"PATH": ""},
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.DEVNULL,
                    limit=self.budget.frame_bytes + 1,
                )
            )
            process = await asyncio.shield(spawn)
            pre_stopped = stop_signal is not None and stop_signal.is_set()
            if pre_stopped:
                # Enter native terminal settlement with no dispatch authority;
                # never fabricate a host terminal candidate before acquisition.
                raw = self._encode(dict(config,cancel_requested=True),self.budget.configuration_bytes)
            if process.stdin is None:
                raise NativeProcessError('native process input is unavailable')
            process.stdin.write(raw)
            await process.stdin.drain()
            if stop_subscription is not None and not pre_stopped:
                owner_task=asyncio.current_task()
                async def observe_stop():
                    future = stop_subscription.future
                    await future
                    if owner_task is not None:
                        owner_task.cancel()
                stop_watcher=asyncio.create_task(observe_stop())
            from lib.agent_core.native_tool_control import NativeToolControl
            tool_callbacks = NativeToolControl(self, process, config, handlers, approvals)
            while True:
                try:
                    line = await tool_callbacks.readline()
                    if (
                        not line
                        or not line.endswith(b"\n")
                        or len(line) > self.budget.frame_bytes + 1
                    ):
                        raise NativeProcessError(
                            "native output frame is missing or oversized"
                        )
                    value = json.loads(line)
                except (ValueError, UnicodeError) as error:
                    raise NativeProcessError("native output protocol failed") from error
                if not isinstance(value, dict):
                    raise NativeProcessError("native output must be an object")
                if value.get('type') != 'tool_request':
                    await tool_callbacks.settle()
                if value.get('type') == 'model_request':
                    if model is None:
                        raise NativeProcessError('native model policy was not supplied')
                    await model.handle(value,process)
                    continue
                if value.get("type") in {"terminal_request","terminal_retry"}:
                    # Native execution is already settled. Terminal projection
                    # may set the task Event for an internal deadline; that fact
                    # must not cancel persistence or rewrite caller provenance.
                    if stop_watcher is not None:
                        stop_watcher.cancel()
                        try: await _joined(stop_watcher)
                        except asyncio.CancelledError: pass
                        stop_watcher = None
                    if stop_subscription is not None:
                        stop_subscription.close()
                        stop_subscription = None
                    if model is not None and model.pending is not None:
                        if model.failure is None:
                            raise NativeProcessError('native terminal preceded model settlement')
                        await _joined(asyncio.create_task(model.abandon()))
                    if terminal is None:
                        raise NativePersistenceError(
                            "native persistence policy was not supplied"
                        )
                    await terminal.handle(value, process)
                    continue
                if value.get('type') == 'approval_request':
                    if approvals is None:
                        raise NativeProcessError('native approval policy was not supplied')
                    await approvals.handle(value, process)
                    continue
                if value.get('type') == 'text_delta':
                    if text is None:
                        raise NativeProcessError('native text consumer was not supplied')
                    await text.handle(value, process)
                    continue
                if value.get("type") in {"round_request", "round_settled", "progress_request", "checkpoint_request"}:
                    if rounds is None:
                        raise NativeProcessError("native round policy was not supplied")
                    await rounds.handle(value, process)
                    continue
                if value.get("type") != "tool_request":
                    if model is not None and model.pending is not None and model.failure is None:
                        raise NativeProcessError('native terminal preceded model settlement')
                    if model is not None and model.failure is not None:
                        raise NativeProcessError('native model callback failed') from model.failure
                    if rounds is not None and rounds.pending is not None:
                        raise NativeProcessError(
                            "native terminal preceded round settlement"
                        )
                    if value.get('type') == 'terminal_committed':
                        if terminal is None:
                            raise NativePersistenceError('native terminal reference requires a policy')
                        value = terminal.resolve_reference(value)
                    elif terminal is not None and terminal.completion_reference:
                        raise NativePersistenceError('selected native terminal reference missing')
                    status = value.get("status")
                    if (
                        status not in {"done", "error", "aborted"}
                        or value.get("type") != status
                    ):
                        raise NativeProcessError("native terminal event is invalid")
                    if terminal is not None and not terminal.completion_reference:
                        terminal.confirm(value)
                    code = await process.wait()
                    if (code == 0) != (status in {"done", "aborted"}):
                        raise NativeProcessError(
                            "native terminal and process exit differ"
                        )
                    if rounds is not None and rounds.checkpoint is not None and rounds.checkpoint.failure is not None:
                        raise NativeRoundError('native checkpoint policy failed') from rounds.checkpoint.failure
                    if rounds is not None and rounds.progress is not None and rounds.progress.failure is not None:
                        raise NativeRoundError('native progress observation callback failed') from rounds.progress.failure
                    if rounds is not None and rounds.preparation_failure is not None:
                        raise NativeRoundError('native round preparation callback failed') from rounds.preparation_failure
                    if tool_callbacks.failure is not None:
                        raise NativeToolError('native host tool callback failed') from tool_callbacks.failure
                    return value
                _rust_bridge.call(
                    'native_validate_tool_request',
                    {
                        'value': {
                            k: value[k]
                            for k in (
                                'version', 'owner_user_id', 'task_id', 'request_id',
                                'arguments', 'name', 'model_call_id', 'model_round',
                            )
                            if k in value
                        },
                        'protocol_version': self.protocol_version,
                        'owner': owner,
                        'task_id': task_id,
                        'handler_names': list(handlers.keys()),
                        'parallel_names': parallel_names,
                        'concurrent': concurrent,
                    },
                )
                tool_callbacks.submit(value)
        except OSError as error:
            raise NativeProcessError("native process transport failed") from error
        finally:
            callback_cleanup_error = None
            if tool_callbacks is not None:
                try:
                    await _joined(asyncio.create_task(tool_callbacks.close()))
                except BaseException as error:
                    logger.debug('native tool callback close failure handled: %s',
                                 type(error).__name__)
                    callback_cleanup_error = error
                tool_failed = tool_callbacks.failure is not None
            if stop_watcher is not None:
                stop_watcher.cancel()
                try:await _joined(stop_watcher)
                except asyncio.CancelledError:pass
            if stop_subscription is not None:stop_subscription.close()
            try:
                if self._image is not None:
                    try:
                        await _joined(self._image)
                    except Exception as diagnostic_error:
                        logger.debug('run failure handled: %s', type(diagnostic_error).__name__)
                        pass
                if process is None and spawn is not None:
                    process = await _joined(spawn)
                if process is not None:
                    await _joined(
                        asyncio.create_task(self._shutdown(process, rounds, terminal, text, approvals, tool_failed, model))
                    )
                if model is not None:
                    primary = sys.exception()
                    try:
                        await _joined(asyncio.create_task(model.abandon()))
                    except BaseException as cleanup_error:
                        if primary is None:
                            raise
                        primary.add_note('native model cleanup failed: ' + type(cleanup_error).__name__)
                if rounds is not None:
                    await _joined(asyncio.create_task(rounds.abandon()))
            finally:
                try:
                    if self._worker_pool is not None and process is not None:
                        await _joined(asyncio.create_task(self._worker_pool.release(process,healthy=sys.exception() is None and callback_cleanup_error is None)))
                finally:
                    done = self._runs.pop(task)
                    done.set_result(None)
            if callback_cleanup_error is not None:
                primary = sys.exception()
                if primary is None:
                    raise callback_cleanup_error
                primary.add_note('native tool cleanup failed: ' + type(callback_cleanup_error).__name__)

    async def _close_owned(self) -> None:
        runs = list(self._runs.items())
        for task, _ in runs:
            task.cancel()
        if runs:
            await _joined(asyncio.gather(*(done for _, done in runs)))
        if self._image is not None:
            image = self._image
            self._image = None
            if not image.cancelled():
                try:
                    descriptor = await _joined(image)
                except Exception as diagnostic_error:
                    logger.debug('_close_owned failure handled: %s', type(diagnostic_error).__name__)
                    return
                descriptor.close()

    async def close(self) -> None:
        self._bind_loop()
        if asyncio.current_task() in self._runs or asyncio.current_task() in self._tool_callbacks:
            raise NativeProcessError("native host callback cannot close its own client")
        self._closed = True
        if self._closing is None:
            self._closing = asyncio.create_task(self._close_owned())
        await _joined(self._closing)
