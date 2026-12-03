"""Swarm scheduling adapter over the canonical child invocation runtime (Rust-backed)."""
from __future__ import annotations

import copy
import math
import os
import time
import uuid
from collections.abc import Callable

from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.liveness import ProgressBeacon, thread_progress_sink
from lib.swarm.persistence_contract import SWARM_CHECKPOINT_MARKER_RESULT_FIELDS
from lib.swarm.presentation_budget import SWARM_TOOL_TIMELINE_DETAIL_CHARS
from lib.swarm.protocol import ArtifactStore, SubAgentResult, SubAgentStatus, SubTaskSpec, SwarmEvent
from lib.swarm.registry import get_role_model_hint, get_role_system_suffix, resolve_model_for_tier, scope_tools_for_spec
from lib.swarm.tools import ARTIFACT_TOOL_NAMES, ARTIFACT_TOOLS
from lib.utils import fast_deepcopy

logger = get_logger(__name__)
_pres_rust = _rust_op("presentation")
_exec_rust = _rust_op("execution")
_orch_rust = _rust_op("orchestrator")

DEFAULT_TOOL_RESULT_MAX_CHARS = 30_000
_SSE_TOOL_PREVIEW_CHARS = SWARM_TOOL_TIMELINE_DETAIL_CHARS
_FLOW_ROUND_MAX_DEPTH = 6
_FLOW_ROUND_MAX_ITEMS = 100
_FLOW_ROUND_MAX_STRING_CHARS = SWARM_TOOL_TIMELINE_DETAIL_CHARS
_FLOW_ROUND_MAX_IMAGE_URI_CHARS = 2 * 1024 * 1024
_FLOW_ROUND_MAX_IMAGE_URIS = 16
_PRESENCE_EDIT_ACTIONS = {
    'write_file': 'written', 'edit_file': 'edited', 'apply_diff': 'patched',
    'apply_diffs': 'patched', 'insert_content': 'inserted', 'insert_contents': 'inserted',
}
SWARM_OUTPUT_LOG_BYTES = 2 * 1024 * 1024
SWARM_OUTPUT_LOG_BUFFER_BYTES = 16 * 1024


def _json_wire(value, _depth: int = 0):
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else str(value)
    if _depth >= _FLOW_ROUND_MAX_DEPTH + 2:
        return None
    if isinstance(value, (list, tuple)):
        return [_json_wire(item, _depth + 1) for item in value]
    if isinstance(value, dict):
        return {str(k): _json_wire(v, _depth + 1) for k, v in value.items()}
    return str(value)


def _safe_flow_image_uri(value) -> str | None:
    return _pres_rust("safe_flow_image_uri", value=_json_wire(value))


def _sanitize_flow_public_value(value, *, depth: int = 0, field_name: str = ''):
    return _pres_rust("sanitize_flow_public_value", value=_json_wire(value),
                      depth=int(depth), field_name=str(field_name or ''))


def flow_canonical_public_round(round_entry: dict, *, agent_id: str, tool_call_id: str,
                                tool_args: dict, tool_content='', task_id: str = '') -> dict:
    return _pres_rust(
        "flow_canonical_public_round", round_entry=_json_wire(round_entry or {}),
        agent_id=str(agent_id), tool_call_id=str(tool_call_id),
        tool_args=_json_wire(tool_args), tool_content=_json_wire(tool_content), task_id=str(task_id),
    )


def flow_structured_result_meta(fn_name: str, results) -> dict:
    return _pres_rust("flow_structured_result_meta", fn_name=str(fn_name or ''), results=_json_wire(results))


class RunArtifactTools:
    """A worker's task-local tool port: its run's artifact handlers first."""
    __slots__ = ('_handlers', 'inherited')

    def __init__(self, handlers: dict, inherited):
        if not set(handlers) <= ARTIFACT_TOOL_NAMES:
            raise ValueError('A run artifact port serves only the artifact tools')
        self._handlers, self.inherited = handlers, inherited

    def resolve(self, name):
        handler = self._handlers.get(name)
        if handler is not None:
            return handler
        return self.inherited.resolve(name) if self.inherited is not None else None

    @property
    def schemas(self) -> list[dict]:
        return []

    @property
    def write_names(self) -> frozenset[str]:
        return frozenset() if self.inherited is None else self.inherited.write_names

    @property
    def idempotent_names(self) -> frozenset[str]:
        return frozenset() if self.inherited is None else self.inherited.idempotent_names

    @property
    def confirmation_names(self) -> frozenset[str]:
        return frozenset() if self.inherited is None else self.inherited.confirmation_names

    @property
    def handle_id(self) -> str:
        return '' if self.inherited is None else self.inherited.handle_id

    @property
    def limits(self):
        return None if self.inherited is None else self.inherited.limits


class SubAgent:
    """Runnable scheduler leaf; the shared invocation is its only executor."""
    retry_owner = 'invocation'

    def __init__(
        self, spec: SubTaskSpec, *, parent_task: dict, all_tools: list,
        system_prompt_base: str = '', model: str = '', thinking_enabled: bool | None = None,
        on_event: Callable | None = None, abort_check: Callable | None = None,
        project_path: str = '', artifact_store: ArtifactStore | None = None,
        stream_sink: Callable | None = None, tool_event_sink: Callable | None = None,
    ):
        from lib.tasks_pkg.child_invocation import build_child_messages
        self.spec, self.parent_task = spec, parent_task
        self.agent_id = f'agent-{spec.role}-{spec.id}'
        self.model = self._resolve_model(spec, model)
        self.thinking_enabled = thinking_enabled
        self.on_event, self.stream_sink, self.tool_event_sink = on_event, stream_sink, tool_event_sink
        self.abort_check = abort_check or (lambda: False)
        self.project_path, self.artifact_store = project_path, artifact_store

        scoped = scope_tools_for_spec(spec, all_tools)
        retained_sel = None
        if spec.retained_agent_id:
            from lib.tools.contracts import tool_schema_name
            retained_sel = [tool_schema_name(t) for t in all_tools]
        self.tools = _orch_rust(
            "prepare_agent_tools", tools=[t for t in scoped if isinstance(t, dict)],
            artifact_tools=list(ARTIFACT_TOOLS) if artifact_store is not None else None,
            retained_selected=retained_sel,
        )
        decision = (parent_task.get('config') or {}).get('_toolOrchestration') or {}
        is_read_only = str(decision.get('multiAgent') or '').lower() == 'read_only'
        if is_read_only:
            from lib.swarm.routing import read_only_swarm_tools
            self.tools = read_only_swarm_tools(parent_task, self.tools)
        self._system_prompt = system_prompt_base
        self._role_policy = _orch_rust(
            "build_role_policy", base_suffix=get_role_system_suffix(spec.role),
            role=spec.role, is_retained=bool(spec.retained_agent_id), is_read_only=is_read_only,
        )
        self._artifact_hint = (
            _orch_rust("build_artifact_hint", keys=[str(k) for k in artifact_store.list_keys()])
            if artifact_store is not None else ''
        )
        output_contract = ''
        if spec.output_schema is not None:
            from lib.swarm.spawn_contracts import output_contract_text
            output_contract = output_contract_text(spec.output_schema)
        self.messages = build_child_messages(
            objective=spec.objective, context=spec.context, system_prompt=system_prompt_base,
            role_policy=self._role_policy, artifact_hint=self._artifact_hint, output_contract=output_contract)
        self.context_task = {'id': self.agent_id, 'config': copy.deepcopy(parent_task.get('config') or {})}
        self.result = SubAgentResult()
        self.progress_beacon = ProgressBeacon()
        self.swarm_key = self.swarm_run_id = self.output_file = ''
        self._checkpoint_writer_epoch = self._round_offset = self._log_bytes = self._tool_count = 0
        self._child = self._durable_checkpoint = self._run_started_at = None
        self._cleaned_up = self._log_initialized = False
        self._last_presence_beat = self._recovered_elapsed = 0.0
        self._log_buffer = bytearray()
        self._card_phase = ''

    def _message_binding(self):
        if getattr(self, '_assignment_message_binding', None) is not None:
            return copy.deepcopy(self._assignment_message_binding)
        if (not self.swarm_key or self.parent_task.get('_transientRuntime')
                or self.parent_task.get('_invocationStorageFree')):
            return None
        from lib.swarm.run_messages import binding_for
        return binding_for(self.parent_task, self.spec, self.swarm_key, run_id=self.swarm_run_id)

    def restore_checkpoint(self, messages: list, rounds: int, result: dict | None = None) -> None:
        from lib.tasks_pkg.child_invocation import build_child_messages
        self.messages = build_child_messages(
            objective=self.spec.objective, context=self.spec.context,
            system_prompt=self._system_prompt, role_policy=self._role_policy,
            artifact_hint=self._artifact_hint, checkpoint_messages=messages,
            swarm_message_binding=self._message_binding())
        self._round_offset = max(0, int(rounds))
        self.result.rounds_used = self._round_offset
        if result:
            for key in ('prompt_tokens', 'completion_tokens', 'total_tokens', 'cost_usd',
                        'tool_calls_made', 'elapsed_seconds', 'artifacts_written', 'artifacts_read',
                        'tool_log', 'reasoning_trace', 'actuals_complete'):
                if key in result:
                    setattr(self.result, key, copy.deepcopy(result[key]))
            self._tool_count = self.result.tool_calls_made

    def request_abort(self) -> bool:
        child = self._child
        if child is None:
            return False
        child['aborted'] = True
        if (ev := child.get('abort_event')) is not None:
            ev.set()
        return True

    def _artifact_environment(self):
        def executor(name, handle):
            def execute(task, tc, fn_name, tc_id, args, rn, row, *rest):
                from lib.tasks_pkg.executor._finalize import _finalize_tool_round
                content = handle(args)
                _finalize_tool_round(task, rn, row, [{'title': name, 'output': content}],
                                     status='error' if content.startswith('Error') else 'done')
                return tc_id, content, False
            return execute
        handlers = {} if self.artifact_store is None else {
            name: executor(name, handle) for name, handle in (
                ('store_artifact', self._handle_store_artifact),
                ('read_artifact', self._handle_read_artifact),
                ('list_artifacts', self._handle_list_artifacts))}
        return RunArtifactTools(handlers, self.parent_task.get('_tool_env'))

    def _write_stream_log(self, chunk: str) -> None:
        if not self.output_file or not chunk or self._log_bytes >= SWARM_OUTPUT_LOG_BYTES:
            return
        try:
            if not self._log_initialized:
                self._log_bytes = os.path.getsize(self.output_file) if os.path.exists(self.output_file) else 0
                self._log_initialized = True
            rem = max(0, SWARM_OUTPUT_LOG_BYTES - self._log_bytes - len(self._log_buffer))
            data = chunk[:rem].encode('utf-8')[:rem].decode('utf-8', errors='ignore').encode('utf-8')
            for off in range(0, len(data), SWARM_OUTPUT_LOG_BUFFER_BYTES):
                part = data[off:off + SWARM_OUTPUT_LOG_BUFFER_BYTES]
                if len(self._log_buffer) + len(part) > SWARM_OUTPUT_LOG_BUFFER_BYTES:
                    self._flush_stream_log()
                self._log_buffer.extend(part)
                if len(self._log_buffer) == SWARM_OUTPUT_LOG_BUFFER_BYTES:
                    self._flush_stream_log()
        except OSError:
            self._log_bytes = SWARM_OUTPUT_LOG_BYTES
            self._log_buffer.clear()

    def _flush_stream_log(self) -> None:
        if not self._log_buffer:
            return
        try:
            os.makedirs(os.path.dirname(self.output_file) or '.', exist_ok=True)
            with open(self.output_file, 'ab') as fp:
                fp.write(self._log_buffer)
            self._log_bytes += len(self._log_buffer)
        except OSError:
            self._log_bytes = SWARM_OUTPUT_LOG_BYTES
        finally:
            self._log_buffer.clear()

    def _project_tool_event(self, event: dict) -> None:
        """Project tool_start/result/complete into tool_log (preserving bounded 'preview' in Rust)."""
        has_err = False
        if event.get('type') == 'tool_complete':
            from lib.tools.result_envelope import tool_result_error
            has_err = bool(tool_result_error(event.get('toolContent')))
        res = _exec_rust(
            "project_tool_event", tool_log=self.result.tool_log, tool_count=self._tool_count,
            child_id=str(self._child["id"]), rounds_used=self.result.rounds_used,
            model=str(self.model or ''), event=_json_wire(event),
            tool_result_has_error=has_err, now_ms=int(time.time() * 1000),
        )
        if not res.get("matched"):
            return
        self.result.tool_log[:] = res["tool_log"]
        self._tool_count = self.result.tool_calls_made = int(res["tool_count"])
        if (edit := res.get("presence_edit")):
            self._presence_record_file(edit[0], edit[1])
        self._emit_event('agent_tool_call', res["tool_name"], **res["emit_kwargs"])
        self._card_phase = 'tool_use'

    def _restate_card_phase(self, *, phase: str) -> None:
        if phase != self._card_phase:
            self._card_phase = phase
            self._emit_event('agent_phase', '', phase=phase, status='running', round_num=self.result.rounds_used)

    def _on_invocation_event(self, event: dict) -> None:
        from lib.agent_core.publication import check_publication
        check_publication()
        plan = _orch_rust(
            "plan_invocation_event", event=_json_wire(event), round_offset=self._round_offset,
            current_rounds=self.result.rounds_used, current_card_phase=self._card_phase,
            current_model=str(self.model or ''), child_model=str((self._child or {}).get('model') or ''),
        )
        self.model = plan["model"]
        self._touch_progress(plan["touch_note"])
        kind = plan["kind"]
        if kind == 'round_start':
            self.result.rounds_used = int(plan["new_rounds_used"])
            self._emit_event('agent_progress', 'Working', round_num=self.result.rounds_used,
                             model=self.model, status='running')
        elif kind == 'delta':
            for field, text in plan.get("chunks") or ():
                self._write_stream_log(text)
                if self.stream_sink:
                    self.stream_sink(field, text)
            if time.monotonic() - self._last_presence_beat >= 5:
                self._last_presence_beat = time.monotonic()
                self._presence_heartbeat()
            if (rp := plan.get("restate_phase")):
                self._restate_card_phase(phase=rp)
        elif kind == 'phase':
            meta = plan.get("meta") or {}
            self._emit_stream_phase(plan["phase"], plan["detail"], **meta)
            self._emit_event('agent_phase', plan["detail"], phase=plan["phase"], status='running',
                             round_num=self.result.rounds_used, **meta)
            self._card_phase = plan["new_card_phase"]
        elif plan.get("project_tool"):
            self._project_tool_event(event)
        elif plan.get("flush_log"):
            self._flush_stream_log()
        if plan.get("forward_tool_sink") and self.tool_event_sink:
            self.tool_event_sink(dict(event, agentId=self.agent_id))

    @staticmethod
    def _merged_child_usage(child: dict, fallback_usage: dict) -> dict:
        usage = child.get('usage') or fallback_usage or {}
        if child.get('_checkpointUsage') and not child.get('_invocationCheckpointUsageMerged'):
            from lib.cost import accumulate_usage_into
            merged: dict = {}
            accumulate_usage_into(merged, child['_checkpointUsage'])
            accumulate_usage_into(merged, usage)
            return merged
        return usage

    def _save_checkpoint(self, child: dict, messages: list, rounds: int) -> None:
        self.messages = messages
        live_rounds = self.result.rounds_used
        if self._run_started_at is not None:
            self.result.elapsed_seconds = self._recovered_elapsed + time.monotonic() - self._run_started_at
        usage = self._merged_child_usage(child, {})
        st = _orch_rust(
            "compute_checkpoint_state",
            child_meta={k: child.get(k) for k in (
                '_invocationCheckpointPhase', '_executionActualsComplete',
                '_usageActualsIncomplete', 'content')},
            round_offset=self._round_offset, rounds=int(rounds), usage=_json_wire(usage),
        )
        self.result.rounds_used = int(st["rounds_used"])
        self.result.checkpoint_phase = st["checkpoint_phase"]
        self.result.actuals_complete = bool(st["actuals_complete"])
        for key in ('prompt_tokens', 'completion_tokens', 'total_tokens', 'cost_usd'):
            setattr(self.result, key, st[key])
        if st["is_terminal_delivery"]:
            self.result.status = 'completed'
            self.result.final_answer = st["final_answer"]
            self._settle_output_contract()
        try:
            self._checkpoint()
        finally:
            if st["restore_live_rounds"]:
                self.result.rounds_used = max(live_rounds, self.result.rounds_used)

    def _admit_recovery_model_dispatch(self):
        from lib.llm.llm_errors import ModelAdmissionRefused
        from lib.storage.errors import StorageError
        try:
            self._recovery_dispatch_guard()
        except StorageError as error:
            raise ModelAdmissionRefused('Durable Swarm model dispatch authority refused') from error

    def _exactly_selected_tool_names(self):
        if not self.spec.tools:
            return ()
        from lib.tools.contracts import tool_schema_name
        return [tool_schema_name(t) for t in self.tools]

    def run(self) -> SubAgentResult:
        """One canonical invocation; scheduler owns retries and aggregation."""
        from lib.llm.request import physical_model_dispatch_scope
        from lib.swarm.message_contract import worker_message_contracts
        from lib.tasks_pkg.child_invocation import create_child_invocation, run_child_invocation
        from lib.turn_verdict import CONTENT_FILTER_CAUSES, CONTENT_FILTER_SETTLEMENT_KEY, derive_task_verdict

        start = time.monotonic()
        self.result.status = 'running'
        self._durable_checkpoint = None
        recovered_elapsed = self.result.elapsed_seconds
        self._recovered_elapsed, self._run_started_at = recovered_elapsed, start
        recovered_result = self.result.to_dict() if self.messages else None
        self._presence_announce()
        verdict_status: str | None = None
        verdict_is_cf = False
        exc_info: dict | None = None
        try:
            timeout_seconds = self.spec.timeout_seconds
            if timeout_seconds:
                timeout_seconds -= recovered_elapsed
                if timeout_seconds <= 0:
                    raise TimeoutError('Invocation active-time allowance exhausted before resume')
            message_binding = self._message_binding()
            child = create_child_invocation(
                self.parent_task, model=self.model, tools=self.tools, objective=self.spec.objective,
                context=self.spec.context, system_prompt=self._system_prompt, role_policy=self._role_policy,
                artifact_hint=self._artifact_hint, project_path=self.project_path,
                thinking_enabled=self.thinking_enabled, checkpoint_messages=self.messages,
                checkpoint_sink=self._save_checkpoint, swarm_message_binding=message_binding,
                checkpoint_result=recovered_result, event_sink=self._on_invocation_event,
                abort_check=self.abort_check, timeout_seconds=timeout_seconds,
                progress_beacon=self.progress_beacon, progress_key=self.spec.id,
                execution_limits=self.spec.execution_limits, output_schema=self.spec.output_schema,
                direct_tool_names=self._exactly_selected_tool_names(), agent_lineage_id=self.agent_id,
            )
            self._child = child
            child['_invocationToolContracts'] = worker_message_contracts(child.get('_invocationToolContracts') or {})
            if self.spec.max_retries is not None:
                child['config']['autoTurnRetryMax'] = self.spec.max_retries
            if message_binding is not None:
                if child.get('_invocationStorageFree'):
                    child.pop('_swarmMessageBinding', None)
                elif self._checkpoint_writer_epoch:
                    child['_swarmCheckpointWriterEpoch'] = self._checkpoint_writer_epoch
            if self.spec.retained_agent_id:
                child['config']['browserWorkKey'] = self.spec.retained_agent_id
            child['_tool_env'] = self._artifact_environment()
            child['_flow_phase'] = 'swarm-agent'
            guard = (self._admit_recovery_model_dispatch
                     if getattr(self, '_recovery_dispatch_guard', None) is not None else None)
            with thread_progress_sink(self.progress_beacon, self.spec.id), physical_model_dispatch_scope(guard):
                run_child_invocation(child)
            verdict = derive_task_verdict(child)
            verdict_status = verdict.status.value
            verdict_is_cf = bool(getattr(verdict, 'cause', None) in CONTENT_FILTER_CAUSES)
        except Exception as error:
            from lib.agent_core.execution_budget import ModelBudgetExceeded
            from lib.llm.llm_errors import AbortedError, AdmissionRefused
            from lib.tasks_pkg.native_parent import NativeParentSettled
            is_ns = isinstance(error, NativeParentSettled)
            is_bo = isinstance(error, ModelBudgetExceeded) and error.reason == 'execution_owner_cancelled'
            exc_info = {
                "is_native_parent_settled": is_ns, "is_budget_owner_cancelled": is_bo,
                "abort_check": bool(self.abort_check()) if (is_ns or is_bo) else False,
                "is_pure_aborted_error": isinstance(error, AbortedError) and not isinstance(error, AdmissionRefused),
                "reason": str(getattr(error, 'reason', '') or ''), "message": str(error),
            }
            logger.warning('[%s] invocation failed', self.agent_id, exc_info=True)
        finally:
            self._flush_stream_log()
            child = self._child or {}
            self.model = child.get('model') or self.model
            self.messages = child.get('messages') or self.messages
            settlement = child.get(CONTENT_FILTER_SETTLEMENT_KEY)
            child_meta = {
                'content': child.get('content') or '', 'thinking': child.get('thinking') or '',
                'error': _json_wire(child.get('error')),
                'segments': [{'type': b.get('type'), 'text': b.get('text')}
                             for b in child.get('segments') or [] if isinstance(b, dict)],
                'aborted': bool(child.get('aborted')), '_abort_reason': child.get('_abort_reason'),
                '_invocationStopReason': child.get('_invocationStopReason'),
                '_invocationDeliveryError': bool(child.get('_invocationDeliveryError')),
                '_invocationCheckpointPhase': child.get('_invocationCheckpointPhase'),
                '_executionActualsComplete': child.get('_executionActualsComplete'),
                '_usageActualsIncomplete': bool(child.get('_usageActualsIncomplete')),
                '_auto_turn_retry_count': int(child.get('_auto_turn_retry_count') or 0),
                '_contentFilterError': settlement.get('error') if isinstance(settlement, dict) else None,
            }
            usage = self._merged_child_usage(child, recovered_result if self._child is None else {})
            settled = _orch_rust(
                "settle_invocation_outcome",
                verdict_status=verdict_status, verdict_is_content_filter=verdict_is_cf,
                exc_info=exc_info, child_meta=child_meta, usage=_json_wire(usage),
                has_child=self._child is not None,
                swarm_parent_stopped=bool(getattr(self, '_swarm_parent_stopped', False)),
                current_checkpoint_phase=self.result.checkpoint_phase,
            )
            self.result.status = settled["status"]
            if settled["error_message"]:
                self.result.error_message = settled["error_message"]
            if settled["recovery_reason"]:
                self.result.recovery_reason = settled["recovery_reason"]
            self.result.final_answer = settled["final_answer"]
            self._settle_output_contract()
            self.result.reasoning_trace = settled["reasoning_trace"]
            self.result.prompt_tokens = settled["prompt_tokens"]
            self.result.completion_tokens = settled["completion_tokens"]
            self.result.total_tokens = settled["total_tokens"]
            self.result.cost_usd = settled["cost_usd"]
            self.result.elapsed_seconds = recovered_elapsed + time.monotonic() - start
            self.result.retry_count = int(settled["retry_count"])
            self.result.checkpoint_phase = settled["checkpoint_phase"]
            if settled["actuals_complete"] is not None:
                self.result.actuals_complete = bool(settled["actuals_complete"])
            try:
                terminal_saved = False
                terminal_outcome = (self.result.status, self.result.error_message)
                if self.spec.retained_agent_id and self.result.status != 'interrupted':
                    if not self._checkpoint(final=True):
                        raise RuntimeError('Retained settlement requires a durable Swarm checkpoint')
                    terminal_saved = True
                    try:
                        from lib.swarm.retained import complete_assignment
                        from lib.tasks_pkg.manager import task_user_id
                        if not complete_assignment(
                            user_id=task_user_id(self.parent_task),
                            tenant_id=str(self.parent_task.get('_tenant_id') or ''),
                            scope=self.spec.retained_scope, agent_id=self.spec.retained_agent_id,
                            run_id=self.spec.retained_run_id, messages=self.messages,
                            result=self.result.to_dict(), task=child,
                        ):
                            self.result.status = 'failed'
                            self.result.error_message = (
                                'Retained memory was reset or superseded before this run could save it')
                    except Exception as error:
                        self.result.status = 'failed'
                        self.result.error_message = (
                            f'Work finished but retained memory could not be saved: {type(error).__name__}')
                        logger.error('[%s] retained memory commit failed', self.agent_id, exc_info=True)
                if not terminal_saved or terminal_outcome != (self.result.status, self.result.error_message):
                    self._checkpoint(final=True)
            finally:
                self._presence_idle()
                self._cleanup()
        return self.result

    def _settle_output_contract(self) -> None:
        if self.result.status != 'completed' or self.spec.output_schema is None:
            return
        from lib.swarm.spawn_contracts import canonical_json, parse_structured_answer
        value, error = parse_structured_answer(self.result.final_answer, self.spec.output_schema)
        if value is None:
            self.result.contract_error = f'output_schema violation: {error}'
        else:
            self.result.final_answer, self.result.contract_error = canonical_json(value), ''

    def _cleanup(self) -> None:
        if self._cleaned_up:
            return
        self._cleaned_up = True
        self.messages = []
        self._durable_checkpoint = self._child = None
        self.context_task.clear()

    def _resolve_model(self, spec: SubTaskSpec, default_model: str) -> str:
        if spec.retained_agent_id:
            context = spec.retained_execution_context
            if not isinstance(context, dict) or context.get('model') != default_model:
                raise ValueError('Retained assignment has no resolved model authority')
            return default_model
        if spec.model_override:
            return spec.model_override
        pt = self.parent_task or {}
        return resolve_model_for_tier(
            get_role_model_hint(spec.role), default_model, role=spec.role,
            provider_id=(pt.get('config') or {}).get('_pinned_provider_id', ''),
            owner_user_id=self._presence_user_id() if pt.get('_userId') is not None else None,
            tenant_id=pt.get('_tenant_id'),
        )

    def _inject_artifact_tools(self):
        self.tools = _orch_rust("prepare_agent_tools", tools=[t for t in self.tools if isinstance(t, dict)],
                                artifact_tools=list(ARTIFACT_TOOLS), retained_selected=None)

    def _emit_event(self, event_type: str, text: str, **extra):
        if not self.on_event:
            return
        try:
            evt = SwarmEvent(
                type=event_type, text=text, agent_id=self.spec.id, role=self.spec.role,
                phase=extra.pop('phase', ''), status=extra.pop('status', ''),
                duration_s=extra.pop('duration_s', 0.0), tokens=extra.pop('tokens', 0),
                round_num=extra.pop('round_num', 0), metadata=extra,
            )
            self.on_event(evt.to_legacy())
        except Exception as e:
            logger.warning('[SubAgent] Event emission error (non-fatal): %s', e, exc_info=True)

    def _emit_stream_phase(self, phase: str, detail: str, **meta):
        if not self.stream_sink:
            return
        try:
            self.stream_sink('phase', detail or '', phase=phase, **meta)
        except Exception as e:
            logger.debug('[Agent:%s] stream_sink phase skipped (%s): %s', self.agent_id, phase, e)

    def _presence_conv_id(self) -> str:
        return (self.parent_task or {}).get('convId') or ''

    def _presence_user_id(self) -> int:
        from lib.tasks_pkg.manager import task_user_id
        return int(task_user_id(self.parent_task))

    def _presence_call(self, fn_name: str, *extra_args, **kwargs) -> None:
        conv_id = self._presence_conv_id()
        if not (self.project_path and conv_id):
            return
        try:
            import lib.presence as _presence
            getattr(_presence, fn_name)(
                self.project_path, conv_id, *extra_args,
                user_id=self._presence_user_id(), agent_id=self.agent_id, **kwargs)
        except Exception as e:
            logger.debug('[%s] presence %s failed: %s', self.agent_id, fn_name, e)

    def _presence_announce(self, phase: str = 'working') -> None:
        self._presence_call(
            'announce', task_id=self.parent_task.get('id', ''), title=self.spec.role,
            objective=self.spec.objective or '',
            parent_title=(self.parent_task.get('config') or {}).get('convTitle') or '', phase=phase)

    def _presence_heartbeat(self, phase: str = 'generating') -> None:
        self._presence_call('heartbeat', phase=phase)

    def _presence_record_file(self, rel_path: str, action: str = 'edited') -> None:
        if rel_path:
            self._presence_call('record_files', [{'path': rel_path, 'action': action}])

    @staticmethod
    def _presence_edited_path(fn_name: str, args: dict) -> str:
        return _exec_rust("presence_edited_path", fn_name=str(fn_name or ''), args=_json_wire(args))["path"]

    def _presence_idle(self) -> None:
        self._presence_call('mark_idle')

    def _touch_progress(self, note: str = '') -> None:
        try:
            self.progress_beacon.touch(self.spec.id, note)
        except Exception as e:
            logger.debug('[Agent:%s] beacon touch failed: %s', self.agent_id, e)

    def _checkpoint(self, *, final: bool = False):
        required = final or self.result.checkpoint_phase in (
            'ready', 'tools_in_flight', 'model_in_flight', 'terminal_delivery')
        if (not self.swarm_key or self.parent_task.get('_transientRuntime')
                or self.parent_task.get('_invocationStorageFree')):
            return False
        try:
            from lib.swarm import persistence
            result = self.result.to_dict()
            task = self._child or self.context_task
            durable, self._durable_checkpoint = self._durable_checkpoint, None
            writer = {'run_id': self.swarm_run_id, 'checkpoint_writer_epoch': self._checkpoint_writer_epoch}
            marker = None if final or not required else self._checkpoint_marker(durable, result, self.messages)
            if marker is not None and persistence.mark_agent_checkpoint(
                    self.swarm_key, self.spec.id, rounds_used=self.result.rounds_used,
                    result=marker, task=task, **writer):
                self._durable_checkpoint = durable
                return True
            settled = self._settled_fields(result)
            result = {k: settled[k] if k in settled else v for k, v in result.items()}
            status = self.result.status or SubAgentStatus.RUNNING.value
            status = 'running' if status == 'interrupted' else status
            checkpoint_id = uuid.uuid4().hex
            appended = self._appended_messages(durable) if required else None
            if appended is not None and persistence.append_agent_checkpoint(
                    self.swarm_key, self.spec.id, base_checkpoint_id=durable[2],
                    base_message_count=len(durable[0]), checkpoint_id=checkpoint_id,
                    messages=appended, result=result, status=status,
                    rounds_used=self.result.rounds_used, task=task, cancellable=not final, **writer):
                durable[0].extend(appended)
                self._durable_checkpoint = (durable[0], settled, checkpoint_id)
                return True
            messages = fast_deepcopy(self.messages)
            ack = persistence.save_agent(
                self.swarm_key, self.spec.id, role=self.spec.role, objective=self.spec.objective,
                status=status, messages=messages, result=result, rounds_used=self.result.rounds_used,
                required=required, task=task, cancellable=not final, checkpoint_id=checkpoint_id, **writer)
            if ack is not None:
                self._durable_checkpoint = (messages, settled,
                                            checkpoint_id if ack.get('checkpoint_id') == checkpoint_id else '')
            return True
        except Exception as e:
            logger.debug('[Agent:%s] checkpoint failed: %s', self.agent_id, e)
            if required:
                raise

    @staticmethod
    def _settled_fields(result: dict) -> dict:
        return fast_deepcopy({k: v for k, v in result.items() if k not in SWARM_CHECKPOINT_MARKER_RESULT_FIELDS})

    @staticmethod
    def _checkpoint_marker(durable, result: dict, messages: list) -> dict | None:
        if durable is None:
            return None
        return _exec_rust("checkpoint_marker", durable_messages=durable[0],
                          settled=durable[1], result=result, messages=messages)

    def _appended_messages(self, durable) -> list | None:
        if durable is None or not durable[2]:
            return None
        return _exec_rust("appended_messages", durable_messages=durable[0],
                          base_checkpoint_id=str(durable[2]), messages=self.messages)

    def _handle_store_artifact(self, args: dict) -> str:
        if self.artifact_store is None:
            return 'Error: artifact store not available'
        key, content = args.get('key', ''), args.get('content', '')
        if not key:
            return _orch_rust("format_artifact_tool_reply", kind="missing_key", quote_key_in_err=True)
        if not content:
            return _orch_rust("format_artifact_tool_reply", kind="missing_content")
        try:
            self.artifact_store.put(key, content, writer_id=self.agent_id, tags=args.get('tags', []))
        except Exception as e:
            return f'Error storing artifact "{key}": {e}'
        self.result.artifacts_written.append(key)
        return _orch_rust("format_artifact_tool_reply", kind="stored", key=key, content_len=len(content))

    def _handle_read_artifact(self, args: dict) -> str:
        if self.artifact_store is None:
            return 'Error: artifact store not available'
        key = args.get('key', '')
        if not key:
            return _orch_rust("format_artifact_tool_reply", kind="missing_key", quote_key_in_err=True)
        try:
            content = self.artifact_store.get(key)
        except Exception as e:
            return f'Error reading artifact "{key}": {e}'
        if not content:
            return _orch_rust("format_artifact_tool_reply", kind="not_found", key=key,
                              available=self.artifact_store.list_keys())
        self.result.artifacts_read.append(key)
        return content

    def _handle_list_artifacts(self, args: dict = None) -> str:
        if self.artifact_store is None:
            return 'Error: artifact store not available'
        tag = (args or {}).get('tag', '')
        try:
            if tag:
                return _orch_rust("format_artifact_tool_reply", kind="list_tag", tag=tag,
                                  available=self.artifact_store.list_keys(tag=tag))
            return self.artifact_store.summary()
        except Exception as e:
            return f'Error listing artifacts: {e}'
