"""Storage-free public composition of Tofu's production agent kernel."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Iterator, Mapping
from contextlib import contextmanager
import os
import threading
import time
from typing import Any
import uuid

from lib.agent_core.run_contract import (
    apply_storage_free_runtime_policy, build_agent_config, project_agent_evidence, project_agent_result,
)
from lib.identity import PERSONAL_USER_ID, PrincipalContext
from lib.log import get_logger
from lib.turn_verdict import terminal_finish_reason
from tofu_agent.models import (
    AgentClosedError, AgentConfigurationError, AgentOverloadedError,
    AgentRequest, AgentResult, AgentTimeoutError, ModelRoutingConfig,
)

logger = get_logger(__name__)
_DEFAULT_MAX_RETAINED_RUNS = 1024
_TERMINAL_STATES = _TERMINAL_EVENTS = frozenset({'done', 'error', 'aborted'})


class _CapacityGate:
    def __init__(self, capacity: int) -> None:
        self.capacity = max(0, int(capacity))
        self._in_flight = 0
        self._lock = threading.Lock()

    def try_acquire(self) -> bool:
        with self._lock:
            if self.capacity and self._in_flight >= self.capacity:
                return False
            self._in_flight += 1
            return True

    def release(self) -> None:
        with self._lock:
            if self._in_flight:
                self._in_flight -= 1

    @property
    def in_flight(self) -> int:
        with self._lock:
            return self._in_flight


class AgentExecution:
    """A submitted run: stream its events, await its result, or abort it."""

    def __init__(self, runtime: 'AgentRuntime', task: dict, request: AgentRequest, *, model: str, public_provider_id: str) -> None:
        self._runtime, self._task, self._request = runtime, task, request
        self._model, self._public_provider_id = model, public_provider_id
        self._terminal, self._nudge = threading.Event(), threading.Event()
        self._async_waiters: dict[asyncio.Event, asyncio.AbstractEventLoop] = {}
        self._waiter_lock = threading.Lock()

    def _notify(self) -> None:
        self._nudge.set()
        with self._waiter_lock:
            for event, loop in self._async_waiters.items():
                try:
                    loop.call_soon_threadsafe(event.set)
                except RuntimeError:
                    pass

    @contextmanager
    def _async_notification(self):
        event = asyncio.Event()
        with self._waiter_lock:
            self._async_waiters[event] = asyncio.get_running_loop()
        try:
            yield event
        finally:
            with self._waiter_lock:
                self._async_waiters.pop(event, None)

    @property
    def task_id(self) -> str:
        return str(self._task.get('id') or '')

    @property
    def status(self) -> str:
        return str(self._task.get('status') or '')

    @property
    def request_id(self) -> str:
        return self._request.request_id

    @property
    def model(self) -> str:
        return self._model

    @property
    def timeout_s(self) -> float | None:
        return self._request.timeout_s

    @property
    def done(self) -> bool:
        return self.status in _TERMINAL_STATES and (self._runtime._native_execution is None or self._terminal.is_set())

    def abort(self) -> bool:
        return self._runtime._abort_execution(self)

    def result(self, timeout_s: float | None = None) -> AgentResult:
        if not self.done and self._runtime._native_execution is not None:
            self._runtime._native_execution.assert_sync_lane()
        timeout = self._request.timeout_s if timeout_s is None else float(timeout_s)
        if timeout is not None and timeout <= 0:
            raise AgentConfigurationError('timeout_s must be positive')
        if not self.done and not self._terminal.wait(timeout):
            raise AgentTimeoutError(f'agent run {self.task_id[:8]} did not finish within {timeout:g}s')
        return AgentResult.from_payload(project_agent_result(self._task, model=self._model, requested_id=self._request.request_id, trajectory_fmt=self._request.trajectory, provider_id=self._public_provider_id))

    def snapshot(self) -> dict:
        return project_agent_result(self._task, model=self._model, requested_id=self._request.request_id, trajectory_fmt=(self._request.trajectory if self.done else None), provider_id=self._public_provider_id)

    def evidence_snapshot(self) -> dict:
        return project_agent_evidence(self._task, model=self._model, requested_id=self._request.request_id, provider_id=self._public_provider_id)

    def resolve_custom_tool_call(self, call_id: str, content: str, *, is_error: bool = False) -> bool:
        call_id = str(call_id or '').strip()
        if not call_id:
            raise AgentConfigurationError('custom tool call_id is required')
        if self._runtime.get(self.task_id) is not self:
            return False
        from lib.tools.tool_env import resolve_client_tool_result
        return resolve_client_tool_result(call_id, str(content or ''), task_id=self.task_id, user_id=self._runtime.principal.require_owner(context='AgentExecution.resolve_custom_tool_call'), is_error=bool(is_error))

    def event_page(self, *, cursor: int = 0) -> dict:
        if not self.done and self._runtime._native_execution is not None:
            self._runtime._native_execution.assert_sync_lane()
        from lib.agent_core.run_contract import project_agent_event_evidence
        from lib.task_replay.task_replay import task_memory_replay_page
        payload = task_memory_replay_page(self._task, max(0, int(cursor))).payload({'task_id': self.task_id})
        payload['events'] = [project_agent_event_evidence(e) for e in payload.get('events') or []]
        return payload

    def _synthetic_terminal(self) -> dict:
        from lib.agent_core.run_contract import project_agent_event_evidence
        return project_agent_event_evidence({'type': self.status, 'taskId': self.task_id, 'finishReason': terminal_finish_reason(self._task), 'usage': self._task.get('usage') or {}, 'error': self._task.get('error')})

    def events(self, *, cursor: int = 0, timeout_s: float | None = None) -> Iterator[dict]:
        from lib.agent_core.run_contract import project_agent_event_evidence
        from lib.task_replay.task_replay import task_memory_replay_page
        deadline = None
        if timeout_s is not None:
            if float(timeout_s) <= 0:
                raise AgentConfigurationError('timeout_s must be positive')
            deadline = time.monotonic() + float(timeout_s)
        next_cursor = max(0, int(cursor))
        while True:
            page = task_memory_replay_page(self._task, next_cursor)
            next_cursor = page.next_cursor
            for event in page.events:
                yield project_agent_event_evidence(event)
                if event.get('type') in _TERMINAL_EVENTS:
                    return
            if self.done:
                if task_memory_replay_page(self._task, next_cursor).events:
                    continue
                yield self._synthetic_terminal()
                return
            remaining = 15.0 if deadline is None else deadline - time.monotonic()
            if remaining <= 0:
                raise AgentTimeoutError(f'agent event stream {self.task_id[:8]} timed out')
            self._nudge.clear()
            if task_memory_replay_page(self._task, next_cursor).events or self.done:
                continue
            self._nudge.wait(min(remaining, 15.0))

    async def result_async(self, timeout_s: float | None = None) -> AgentResult:
        timeout = self._request.timeout_s if timeout_s is None else float(timeout_s)
        if timeout is not None and timeout <= 0:
            raise AgentConfigurationError('timeout_s must be positive')
        deadline = None if timeout is None else time.monotonic() + timeout
        with self._async_notification() as notification:
            while not self.done:
                notification.clear()
                if self.done:
                    break
                remaining = 15.0 if deadline is None else deadline - time.monotonic()
                if remaining <= 0:
                    raise AgentTimeoutError(f'agent run {self.task_id[:8]} timed out')
                try:
                    await asyncio.wait_for(notification.wait(), min(remaining, 15.0))
                except TimeoutError:
                    pass
        return self.result(timeout)

    async def events_async(self, *, cursor: int = 0, timeout_s: float | None = None) -> AsyncIterator[dict]:
        from lib.agent_core.run_contract import project_agent_event_evidence
        from lib.task_replay.task_replay import task_memory_replay_page
        if timeout_s is not None and float(timeout_s) <= 0:
            raise AgentConfigurationError('timeout_s must be positive')
        deadline = None if timeout_s is None else time.monotonic() + float(timeout_s)
        next_cursor = max(0, int(cursor))
        with self._async_notification() as notification:
            while True:
                notification.clear()
                page = task_memory_replay_page(self._task, next_cursor)
                next_cursor = page.next_cursor
                for event in page.events:
                    yield project_agent_event_evidence(event)
                    if event.get('type') in _TERMINAL_EVENTS:
                        return
                if self.done:
                    if task_memory_replay_page(self._task, next_cursor).events:
                        continue
                    yield self._synthetic_terminal()
                    return
                remaining = 15.0 if deadline is None else deadline - time.monotonic()
                if remaining <= 0:
                    raise AgentTimeoutError(f'agent event stream {self.task_id[:8]} timed out')
                try:
                    await asyncio.wait_for(notification.wait(), min(remaining, 15.0))
                except TimeoutError:
                    pass


class AgentRuntime:
    """Embeddable Tofu runtime with no database or full Tofu frontend lifecycle."""

    def __init__(
        self, *, principal: PrincipalContext, model_routing: ModelRoutingConfig | Mapping[str, Any] | None = None,
        model_routing_source: str = 'runtime', max_inflight: int | None = None,
        max_retained_runs: int | None = None, harness_profile: str = 'auto',
        native_execution=None, native_repository=None, remote_principal: bool = True,
    ) -> None:
        if not isinstance(principal, PrincipalContext):
            raise TypeError('AgentRuntime principal must be PrincipalContext')
        principal.require_owner(context='AgentRuntime')
        if model_routing is not None and not isinstance(model_routing, ModelRoutingConfig):
            model_routing = ModelRoutingConfig.from_mapping(model_routing)
        if native_execution is not None:
            from tofu_agent.native_runtime import NativeAgentConfiguration
            if not isinstance(native_execution, NativeAgentConfiguration):
                raise AgentConfigurationError('native_execution requires NativeAgentConfiguration')
        self._native_execution = native_execution
        self._repository_runtime = None
        if native_repository is not None:
            from tofu_agent.native_repository import NativeRepositoryConfiguration
            if not isinstance(native_repository, NativeRepositoryConfiguration):
                raise AgentConfigurationError('native_repository requires NativeRepositoryConfiguration')
            self._repository_runtime = native_repository.create_runtime()
        self.principal, self.remote_principal = principal, bool(remote_principal)
        from tofu_agent.harness_profile import validate_harness_profile
        self.harness_profile = validate_harness_profile(harness_profile)
        self.model_routing = model_routing
        self.model_routing_source = str(model_routing_source or 'runtime')
        self.default_model = dict(model_routing.model) if model_routing is not None else None
        from runtime_guards import UNLIMITED, resolve_resource_budget
        from lib.agent_core.worker_executor import RecoverableAgentExecutor
        configured_capacity = max_inflight
        if configured_capacity is None:
            try:
                configured_capacity = int(os.environ.get('TOFU_AGENT_MAX_INFLIGHT', '0'))
            except ValueError as exc:
                raise AgentConfigurationError('TOFU_AGENT_MAX_INFLIGHT must be an integer') from exc
        if isinstance(configured_capacity, bool) or not isinstance(configured_capacity, int) or configured_capacity < 0:
            raise AgentConfigurationError('max_inflight must be a nonnegative integer or None')
        self._gate = _CapacityGate(configured_capacity)
        idle_workers = resolve_resource_budget('TOFU_AGENT_WORKERS', minimum=1, maximum=UNLIMITED)
        self._executor = RecoverableAgentExecutor(max_workers=idle_workers, queue_capacity=0, max_abandoned_workers=1, thread_name_prefix='tofu-embedded-agent', metric_pool='embedded-agent')
        self._max_retained_runs = max(16, int(max_retained_runs)) if max_retained_runs is not None else _DEFAULT_MAX_RETAINED_RUNS
        self._executions: dict[str, AgentExecution] = {}
        self._active: set[str] = set()
        self._lock = threading.RLock()
        self._closed = False

    @classmethod
    def local(
        cls, *, model_routing: ModelRoutingConfig | Mapping[str, Any] | None = None,
        model_routing_source: str = 'runtime', owner_user_id: int = PERSONAL_USER_ID,
        subject_id: str = 'local:developer', max_inflight: int | None = None,
        harness_profile: str = 'auto', native_execution=None, native_repository=None, remote_principal: bool = True,
    ) -> 'AgentRuntime':
        if model_routing is None:
            model_routing = ModelRoutingConfig.from_env()
        principal = PrincipalContext.user(subject_id=subject_id, owner_user_id=owner_user_id, scopes={'agents:run', 'tasks:read', 'tasks:abort'})
        return cls(
            principal=principal, model_routing=model_routing, model_routing_source=model_routing_source,
            max_inflight=max_inflight, harness_profile=harness_profile, native_execution=native_execution,
            native_repository=native_repository, remote_principal=remote_principal,
        )

    @property
    def in_flight(self) -> int:
        return self._gate.in_flight

    @property
    def capacity(self) -> int:
        return self._gate.capacity

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    def configure_model_routing(self, model_routing: ModelRoutingConfig | Mapping[str, Any] | None, *, source: str = 'runtime') -> None:
        if model_routing is not None and not isinstance(model_routing, ModelRoutingConfig):
            model_routing = ModelRoutingConfig.from_mapping(model_routing)
        with self._lock:
            if self._closed:
                raise AgentClosedError('AgentRuntime is closed')
            self.model_routing = model_routing
            self.default_model = dict(model_routing.model) if model_routing is not None else None
            self.model_routing_source = str(source or 'runtime')

    def _coerce_request(
        self, messages: list[dict] | AgentRequest, *, model=None, routing=None, model_routing=None,
        config=None, capabilities=None, custom_tools=None, custom_tools_mode: str = 'augment',
        trajectory: str | None = None, conversation_id: str = '', request_id: str = '', timeout_s: float | None = 600.0,
    ) -> AgentRequest:
        if isinstance(messages, AgentRequest):
            if any((model, routing, model_routing, config, capabilities, custom_tools, trajectory, conversation_id, request_id)) or custom_tools_mode != 'augment' or timeout_s != 600.0:
                raise AgentConfigurationError('an AgentRequest cannot be combined with keyword overrides')
            return messages
        return AgentRequest(
            messages=messages, model=model, routing=routing or {}, model_routing=model_routing,
            config=config or {}, capabilities=capabilities or {}, custom_tools=custom_tools or [],
            custom_tools_mode=custom_tools_mode, trajectory=trajectory,
            conversation_id=conversation_id, request_id=request_id, timeout_s=timeout_s,
        )

    def start(
        self, messages: list[dict] | AgentRequest, *, model=None, routing=None, model_routing=None,
        config=None, capabilities=None, custom_tools=None, custom_tools_mode: str = 'augment',
        trajectory: str | None = None, conversation_id: str = '', request_id: str = '', timeout_s: float | None = 600.0,
    ) -> AgentExecution:
        request = self._coerce_request(
            messages, model=model, routing=routing, model_routing=model_routing, config=config,
            capabilities=capabilities, custom_tools=custom_tools, custom_tools_mode=custom_tools_mode,
            trajectory=trajectory, conversation_id=conversation_id, request_id=request_id, timeout_s=timeout_s,
        )
        run_deadline = None if request.timeout_s is None else time.time() + request.timeout_s
        with self._lock:
            if self._closed:
                raise AgentClosedError('AgentRuntime is closed')
            runtime_model_routing, runtime_default_model = self.model_routing, self.default_model
        selected_access = request.model_routing or runtime_model_routing
        selected_model_ref = request.model or runtime_default_model
        if selected_access is None or selected_model_ref is None:
            raise AgentConfigurationError('no v2 model access configured; pass model_routing=... or set TOFU_AGENT_MODEL_ROUTING')
        from lib.model_routing import parse_native_model_selection
        try:
            selection = parse_native_model_selection({'model': selected_model_ref, 'routing': request.routing or selected_access.routing})
        except ValueError as exc:
            raise AgentConfigurationError(str(exc)) from exc
        selected_model = selection.model.model_id if selection.model is not None else selection.provider_offering.offering_id
        if request.trajectory:
            from lib.trajectory import AVAILABLE_FORMATS
            if request.trajectory not in AVAILABLE_FORMATS:
                raise AgentConfigurationError(f'unknown trajectory format {request.trajectory!r}; expected one of {list(AVAILABLE_FORMATS)}')
        if not request.request_id:
            request.request_id = f'run-{uuid.uuid4().hex[:20]}'
        cfg = apply_storage_free_runtime_policy(build_agent_config(selected_model, request.config, request.capabilities))
        if run_deadline is not None:
            from lib.agent_core.execution_limits import with_run_deadline
            cfg['executionLimits'] = with_run_deadline(cfg.get('executionLimits'), run_deadline)
        from tofu_agent.harness_profile import apply_harness_profile
        cfg = apply_harness_profile(cfg, self.harness_profile)
        route_group, tool_env, owner_tag = None, None, self.principal.subject_id
        try:
            from lib.model_routing import InMemoryModelRoutingRepository, OwnerBoundary, mint_routed_slot_group
            repository = InMemoryModelRoutingRepository()
            boundary = OwnerBoundary.create(self.principal.require_owner(context='AgentRuntime.start'), self.principal.tenant_id)
            repository.compare_and_swap(boundary, selected_access.document, expected_revision=0)
            for secret_reference, secret_value in selected_access.credential_secrets.items():
                repository.put_secret(boundary, secret_value, secret_reference=secret_reference)
            route_group = mint_routed_slot_group(repository, boundary, selection, owner_tag=owner_tag)
            if request.custom_tools:
                from lib.tools.tool_env import mint_tool_env
                tool_env = mint_tool_env(tools=request.custom_tools, owner=owner_tag)
                cfg.update(_customToolSchemas=tool_env.schemas, _customToolContracts=tool_env.contract_documents, _customToolsMode=request.custom_tools_mode)
                if request.custom_tools_mode == 'exclusive':
                    cfg['_explicitToolSchemas'] = list(tool_env.schemas)
        except Exception:
            if route_group is not None:
                from lib.model_routing import dispose_routed_slot_group
                dispose_routed_slot_group(route_group)
            raise
        if not self._gate.try_acquire():
            self._dispose_resources(route_group, tool_env)
            raise AgentOverloadedError(f'AgentRuntime max_inflight={self.capacity} runs are already in flight')
        from lib.tasks_pkg.manager import create_task
        conversation = request.conversation_id or f'agent-{uuid.uuid4().hex[:12]}'
        try:
            task = create_task(conversation, request.messages, cfg, principal=self.principal, supersede=False, transient=True)
        except Exception:
            self._gate.release()
            self._dispose_resources(route_group, tool_env)
            raise
        task.update(_api_v1=True, _publicAgentRuntime=True, _pinned_provider_id=route_group.pin_id, _requestedModelRef=dict(selected_model_ref), _model_routing_selection=selection)
        if self.remote_principal:
            task['_via_agent_run'] = True
        if self._repository_runtime is not None:
            task['_repository_runtime'] = self._repository_runtime
        if request.request_id:
            task['_requestId'] = request.request_id
        if tool_env is not None:
            task['_tool_env'] = tool_env
        from lib.model_routing import bind_request_routing_authority
        bind_request_routing_authority(task, repository, boundary)
        execution = AgentExecution(self, task, request, model=selected_model, public_provider_id=route_group.candidates[0].provider_id)
        task['_transientEventNotifier'] = execution._notify
        cleaned, worker_joined = {'value': False}, {'value': False}

        def _cleanup(_task_id: str) -> None:
            with self._lock:
                if cleaned['value'] or not worker_joined['value']:
                    return
                cleaned['value'] = True
            if self._native_execution is not None:
                from lib.mcp.tool_search import release_transient_task_selection
                release_transient_task_selection(task)
            self._dispose_resources(route_group, tool_env)
            self._gate.release()
            with self._lock:
                self._active.discard(_task_id)
                execution._terminal.set()
            execution._notify()
            task.pop('_transientEventNotifier', None)

        from lib.agent_core.admission import on_terminal
        on_terminal(task['id'], _cleanup)
        with self._lock:
            self._executions[task['id']] = execution
            self._active.add(task['id'])
            self._prune_retained_locked()
        try:
            if self._native_execution is not None:
                self._native_execution.bind_task(task, principal=self.principal, repository=repository, selection=selection, route_group=route_group)
            from lib.tasks_pkg.spawn import spawn_task
            worker = spawn_task(task, executor=self._executor)

            def joined(_future=None):
                with self._lock:
                    worker_joined['value'] = True
                if task.get('status') in _TERMINAL_STATES:
                    _cleanup(task['id'])

            worker.add_done_callback(joined) if worker is not None else joined()
        except Exception as exc:
            task.update(status='error', finishReason='error', error={'kind': 'runtime_spawn_failed', 'message': str(exc)})
            with self._lock:
                worker_joined['value'] = True
            from lib.agent_core.admission import fire_terminal_callbacks
            fire_terminal_callbacks(task['id'])
            _cleanup(task['id'])
            raise
        return execution

    @staticmethod
    def _dispose_resources(route_group, tool_env) -> None:
        if route_group is not None:
            try:
                from lib.model_routing import dispose_routed_slot_group
                dispose_routed_slot_group(route_group)
            except Exception as exc:
                logger.error('model-routing cleanup failed: %s', exc, exc_info=True)
        if tool_env is not None:
            try:
                from lib.tools.tool_env import dispose_tool_env
                dispose_tool_env(tool_env)
            except Exception as exc:
                logger.error('tool environment cleanup failed: %s', exc, exc_info=True)

    def _prune_retained_locked(self) -> None:
        overflow = len(self._executions) - self._max_retained_runs
        if overflow <= 0:
            return
        for task_id, execution in tuple(self._executions.items()):
            if overflow <= 0:
                break
            if execution.done and task_id not in self._active:
                self._executions.pop(task_id, None)
                overflow -= 1

    def get(self, task_id: str) -> AgentExecution | None:
        with self._lock:
            execution = self._executions.get(str(task_id or ''))
        if execution is None or int(execution._task.get('_userId') or 0) != self.principal.require_owner(context='AgentRuntime.get'):
            return None
        return execution

    def _abort_execution(self, execution: AgentExecution) -> bool:
        if self.get(execution.task_id) is not execution:
            return False
        from lib.tasks_pkg.manager.cancellation import cancel_task
        receipt = cancel_task(execution.task_id, user_id=self.principal.require_owner(context='AgentRuntime.abort'), source='agent-runtime')
        if receipt.get('signalled'):
            self._executor.cancel_task(execution.task_id)
            return True
        return False

    def run(self, messages: list[dict] | AgentRequest, **kwargs) -> AgentResult:
        if self._native_execution is not None:
            self._native_execution.assert_sync_lane()
        return self.start(messages, **kwargs).result()

    def stream(self, messages: list[dict] | AgentRequest, **kwargs) -> Iterator[dict]:
        if self._native_execution is not None:
            self._native_execution.assert_sync_lane()
        execution = self.start(messages, **kwargs)
        yield from execution.events(timeout_s=execution.timeout_s)

    async def run_async(self, messages: list[dict] | AgentRequest, **kwargs) -> AgentResult:
        return await self.start(messages, **kwargs).result_async()

    async def stream_async(self, messages: list[dict] | AgentRequest, **kwargs) -> AsyncIterator[dict]:
        execution = self.start(messages, **kwargs)
        async for event in execution.events_async(timeout_s=execution.timeout_s):
            yield event

    def close(self, *, abort: bool = True, timeout_s: float = 5.0) -> None:
        with self._lock:
            if self._active and self._native_execution is not None:
                self._native_execution.assert_sync_lane()
            self._closed = True
            active = [self._executions[tid] for tid in tuple(self._active) if tid in self._executions]
        if abort:
            for execution in active:
                execution.abort()
        deadline = time.monotonic() + max(0.0, float(timeout_s))
        for execution in active:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            execution._terminal.wait(remaining)
        if any(not e._terminal.is_set() for e in active):
            raise AgentTimeoutError('SDK teardown has not joined; retain borrowed resources and retry close')
        if self._repository_runtime is not None:
            self._repository_runtime.close()
        self._executor.shutdown(wait=False, cancel_futures=abort)

    async def close_async(self, *, abort: bool = True, timeout_s: float = 5.0) -> None:
        await asyncio.to_thread(self.close, abort=abort, timeout_s=timeout_s)

    def __enter__(self) -> 'AgentRuntime':
        return self

    def __exit__(self, exc_type, exc, traceback) -> None:
        self.close()


__all__ = ['AgentExecution', 'AgentRuntime']
