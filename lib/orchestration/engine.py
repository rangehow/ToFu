"""Execute a tofu.orchestration/v1 graph via Rust-backed step & loop runtimes."""

from __future__ import annotations

import threading
from collections.abc import Callable

from lib.agent_core.publication import ChildPublicationRevoked, check_publication
from lib.agent_verdict import (
    classify_verdict as _classify_verdict_core,
    parse_progress as _parse_progress,
)
from lib.log import get_logger
from lib.orchestration._role_axes import VERIFIER_ROLES
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration._subflow_expansion import expand_subflows
from lib.orchestration._validate import validate_definition
from lib.orchestration.agent_runner import OrchestrationAgentRunnerConfig, OrchestrationInvocationRunner
from lib.orchestration.branch_runtime import OrchestrationBranchRuntime
from lib.orchestration.budget import OrchestrationAgentBudget
from lib.orchestration.dataflow import OrchestrationDataflow
from lib.orchestration.execution_runtime import OrchestrationExecutionRuntime
from lib.orchestration.feedback import (
    CARRY_ATTEMPT_CHARS as _CARRY_ATTEMPT_CHARS,
    CARRY_FEEDBACK_CHARS as _CARRY_FEEDBACK_CHARS,
    STUCK_JACCARD as _STUCK_JACCARD,
    OrchestrationFeedbackState,
)
from lib.orchestration.graph import FlowExecutionError, GraphNavigator
from lib.orchestration.human_gate_request_identity import HumanGateRequestIdentity
from lib.orchestration.human_gate_runtime import OrchestrationHumanGateRuntime
from lib.orchestration.human_gate_runtime_ports import HumanGateRequestPorts
from lib.orchestration.loop_policy import DEFAULT_EXECUTOR_MAX_ITERATIONS, bounded_executor_iterations
from lib.orchestration.loop_runtime import OrchestrationLoopAborted, OrchestrationLoopRuntime
from lib.orchestration.outcome_ledger import OrchestrationOutcomeLedger
from lib.orchestration.parallel_runtime import OrchestrationParallelAborted, OrchestrationParallelRuntime
from lib.orchestration.plan import compile_plan
from lib.orchestration.progress import (
    REPLAN_SUMMARY_CHARS as _PROGRESS_SUMMARY_CHARS,
    OrchestrationProgressLedger,
)
from lib.orchestration.replan_runtime import OrchestrationReplanRuntime
from lib.orchestration.role_runtime import OrchestrationRoleRuntime
from lib.orchestration.runner_result import OrchestrationAgentResult, OrchestrationAgentRunnerPort
from lib.orchestration.subflow_runtime import OrchestrationSubflowAborted, OrchestrationSubflowRuntime
from lib.orchestration.trace import (
    TRACE_INPUT_CHARS as _TRACE_INPUT_CHARS,
    TRACE_OUTPUT_CHARS as _TRACE_OUTPUT_CHARS,
    OrchestrationTraceRecorder,
)
from lib.orchestration.transcript import OrchestrationTranscript
from lib.swarm.resource_policy import swarm_max_parallel

logger = get_logger(__name__)
_DEFAULT_MAX_AGENTS = 200
_DEFAULT_PARALLEL = swarm_max_parallel()


def _proxy(owner: str, getter: str, setter: str | None = None) -> property:
    return property(
        lambda self: getattr(getattr(self, owner), getter)(),
        (lambda self, v: getattr(getattr(self, owner), setter)(v)) if setter else None,
    )


class FlowExecutor:
    """Interpret and run one orchestration definition."""

    def __init__(
        self, definition: dict, *,
        agent_runner: OrchestrationAgentRunnerPort | None = None,
        on_event: Callable | None = None, abort_check: Callable | None = None,
        max_agents: int = _DEFAULT_MAX_AGENTS,
        max_iterations: int = DEFAULT_EXECUTOR_MAX_ITERATIONS,
        max_parallel: int = _DEFAULT_PARALLEL, loop_budget_policy: str = 'bounded',
        parent_task: dict | None = None, all_tools: list | None = None,
        model: str = '', model_routing_policy: str = 'role_tier',
        worker_context_policy: str = 'handoff', project_path: str = '',
        system_prompt_base: str = '', thinking_enabled: bool | None = None,
        subflow_resolver: Callable | None = None,
        human_gate_ports: HumanGateRequestPorts | None = None,
        human_gate_scope: str = '', human_gate_owner_user_id: int | None = None,
        execution_journal=None, native_flow_library=None,
        _agent_budget: OrchestrationAgentBudget | None = None,
        _human_gate_identity: HumanGateRequestIdentity | None = None,
        _subflow_depth: int = 0,
    ):
        if execution_journal is not None and worker_context_policy != execution_journal.worker_context_policy:
            raise FlowExecutionError('execution journal worker context policy does not match')
        self._journal, self._source_resolver = execution_journal, subflow_resolver
        if self._journal is not None:
            subflow_resolver = self._journal.resolver(subflow_resolver)
        verdict = validate_definition(definition)
        if not verdict['ok']:
            raise FlowExecutionError('cannot execute invalid definition: ' + '; '.join(verdict['errors']))
        try:
            definition = expand_subflows(definition, resolver=subflow_resolver)
        except ValueError as e:
            raise FlowExecutionError(f'subflow expansion failed: {e}') from e

        self.defn = definition
        self.nodes: dict[str, dict] = {n['id']: n for n in definition.get('nodes', [])}
        self._on_event = on_event
        requested_abort = abort_check or (lambda: False)
        self._abort_check = (
            (lambda: requested_abort() or self._journal.abort_requested())
            if self._journal is not None else requested_abort
        )
        self._agent_budget = _agent_budget or OrchestrationAgentBudget(max(1, int(max_agents)))
        self.max_agents = self._agent_budget.limit
        self.max_iterations = bounded_executor_iterations(max_iterations)
        self.max_parallel = max(1, int(max_parallel))
        self._loop_budget_policy = str(loop_budget_policy or 'bounded')

        self._default_runner_config = OrchestrationAgentRunnerConfig(
            parent_task=parent_task, all_tools=all_tools or [], model=model,
            model_routing_policy=model_routing_policy, worker_context_policy=worker_context_policy,
            project_path=project_path, system_prompt_base=system_prompt_base or '',
            thinking_enabled=thinking_enabled,
        )
        self._default_runner_adapter = OrchestrationInvocationRunner(
            self._default_runner_config, emit=self._emit, abort_check=self._abort_check,
        )
        self._injected_runner = agent_runner
        self._runner = agent_runner or self._default_runner
        if self._journal is not None:
            self._runner = self._journal.runner(
                self._runner, on_replay=self._agent_budget.release,
                context_snapshot=self._default_runner_adapter.snapshot_worker_context,
                context_restore=self._default_runner_adapter.restore_worker_context,
                prepare_before_admission=agent_runner is None,
                runner_owner=self._default_runner_adapter,
            )
        self._custom_runner = agent_runner is not None
        self._subflow_resolver, self._subflow_depth = subflow_resolver, int(_subflow_depth)
        self._human_gate_ports = human_gate_ports
        self._human_gate_owner_user_id = self._resolve_human_gate_owner(parent_task, human_gate_owner_user_id)
        parent_task_id = str(parent_task.get('id') or '') if isinstance(parent_task, dict) else ''
        self._human_gate_identity = _human_gate_identity or HumanGateRequestIdentity(human_gate_scope or parent_task_id)

        self._native_flow_library, self._nav = self._init_navigator(parent_task, native_flow_library, definition)
        self.fwd, self.rev = self._nav.fwd, self._nav.rev
        self._agents_run, self._cur_iteration, self._lock = 0, 0, threading.Lock()
        self._transcript_ledger = OrchestrationTranscript(lock=self._lock)
        self._dataflow = OrchestrationDataflow(lock=self._lock)
        self._progress = OrchestrationProgressLedger(lock=self._lock)
        self._feedback = OrchestrationFeedbackState(lock=self._lock)
        self._outcomes = OrchestrationOutcomeLedger(lock=self._lock)
        self._trace_recorder = OrchestrationTraceRecorder(emit=self._emit, lock=self._lock)
        self._role_runtime = OrchestrationRoleRuntime(
            budget=self._agent_budget, runner=self._runner, dataflow=self._dataflow,
            feedback=self._feedback, progress=self._progress, outcomes=self._outcomes,
            trace_recorder=self._trace_recorder, transcript=self._transcript_ledger,
            emit=self._emit, on_agent_claimed=self._increment_agents_run,
            worker_context_policy=worker_context_policy,
        )
        self._subflow_runtime = OrchestrationSubflowRuntime(
            budget=self._agent_budget, depth=self._subflow_depth, resolver=self._subflow_resolver,
            child_executor_factory=self._make_isolated_child,
            scoped_child_executor_factory=(
                (lambda defn, nid: self._make_isolated_child(defn, journal=self._journal.child(nid)))
                if self._journal is not None else None
            ),
            dataflow=self._dataflow, outcomes=self._outcomes, trace_recorder=self._trace_recorder,
            transcript=self._transcript_ledger, emit=self._emit,
            on_child_agents=self._increment_agents_run_by,
        )
        self._replan_runtime = OrchestrationReplanRuntime(
            nodes=self.nodes, progress=self._progress, transcript=self._transcript_ledger,
            run_role=self._run_role, verifier_roles=VERIFIER_ROLES, summary_limit=_PROGRESS_SUMMARY_CHARS,
        )
        self._loop_runtime = OrchestrationLoopRuntime(
            navigator=self._nav, nodes=self.nodes, max_iterations=self.max_iterations,
            budget_policy=self._loop_budget_policy, feedback=self._feedback,
            progress=self._progress, outcomes=self._outcomes, transcript=self._transcript_ledger,
            emit=self._emit, abort_check=self._abort_check, walk=self._walk,
            run_replan=self._run_replan, classify_verdict=self._classify_verdict,
            progress_parser=lambda text: _parse_progress(text),
            on_iteration_change=self._set_current_iteration,
        )
        self._parallel_runtime = OrchestrationParallelRuntime(
            navigator=self._nav, branches=lambda nid: list(self.fwd.get(nid, [])),
            walk=self._walk, outcomes=self._outcomes, emit=self._emit,
            max_parallel=self.max_parallel, current_iteration=lambda: self._cur_iteration,
            abort_errors=(_AbortSignal,),
        )
        self._branch_runtime = OrchestrationBranchRuntime(
            navigator=self._nav, nodes=self.nodes,
            successors=lambda nid: list(self.fwd.get(nid, [])),
            run_classifier=lambda node, ctx: self._role_runtime.run_output(node, ctx, iteration=self._cur_iteration),
            emit=self._emit,
        )
        self._human_gates = OrchestrationHumanGateRuntime(
            emit=self._emit, abort_check=self._abort_check, ports=human_gate_ports,
            identity=self._human_gate_identity, owner_user_id=self._human_gate_owner_user_id,
        )
        self._execution_runtime = OrchestrationExecutionRuntime(
            definition=self.defn, nodes=self.nodes, navigator=self._nav,
            dataflow=self._dataflow, outcomes=self._outcomes,
            transcript=self._transcript_ledger, trace=self._trace_recorder,
            walk=lambda nid, ctx: self._walk(nid, ctx), agents_run=lambda: self.agents_run,
            propagate_delivery_errors=self._journal is not None,
            emit=lambda event: self._emit(event), abort_errors=(_AbortSignal,),
        )

    @staticmethod
    def _resolve_human_gate_owner(parent_task: dict | None, owner_user_id: int | None) -> int | None:
        parent_owner = None
        if isinstance(parent_task, dict) and parent_task.get('_userId') is not None:
            from lib.tasks_pkg.manager import task_user_id
            parent_owner = task_user_id(parent_task)
        if owner_user_id is not None:
            from lib.identity import require_user_id
            owner_user_id = require_user_id(owner_user_id, context='orchestration human gate owner')
        if parent_owner is not None and owner_user_id is not None and parent_owner != owner_user_id:
            raise ValueError('orchestration human gate owner does not match parent task')
        return parent_owner if parent_owner is not None else owner_user_id

    def _init_navigator(self, parent_task, native_flow_library, definition):
        native_parent = (parent_task or {}).get('_nativePreparedInvocation')
        if native_parent is not None:
            from lib.tasks_pkg.native_invocation import NativePreparedInvocation
            if not isinstance(native_parent, NativePreparedInvocation):
                raise FlowExecutionError('native Flow parent execution owner is not issued')
            if native_parent.flow_scheduler is not None:
                if native_flow_library is not None and native_flow_library is not native_parent.flow_scheduler:
                    raise FlowExecutionError('native Flow scheduler differs from the parent execution owner')
                native_flow_library = native_parent.flow_scheduler
        if native_flow_library is None:
            return None, GraphNavigator.from_edges(self.nodes, definition.get('edges', []))
        from lib.identity import PrincipalContext
        from lib.orchestration.native_flow import NativeFlowBinding, NativeFlowLibrary
        from lib.tasks_pkg.manager import task_user_id
        if not isinstance(native_flow_library, NativeFlowLibrary) or not parent_task or not parent_task.get('id'):
            raise FlowExecutionError('native Flow scheduler requires its explicit parent identity')
        task_user_id(parent_task)
        principal = PrincipalContext.from_payload(parent_task['_principalContext'])
        if native_parent is not None:
            from lib.agent_core.execution_budget import ExecutionBudget
            account = parent_task.get('_executionBudget')
            if (native_parent.principal != principal or parent_task.get('status') not in {'pending', 'running'}
                    or not isinstance(account, ExecutionBudget)):
                raise FlowExecutionError('native Flow scheduler parent authority differs')
            try:
                account.validate_child_model_parent(parent_task, parent_task['_userId'])
            except ValueError as error:
                raise FlowExecutionError('native Flow scheduler parent is not the live actor') from error
        nav = NativeFlowBinding(
            native_flow_library, PrincipalContext.from_payload(parent_task['_principalContext']),
            parent_task['id'], self.nodes, definition.get('edges', []),
        )
        return native_flow_library, nav

    def run(self, *, initial_context: str = '') -> dict:
        try:
            if self._native_flow_library is not None:
                with self._nav.run_scope():
                    return self._execution_runtime.run(initial_context=initial_context)
            return self._execution_runtime.run(initial_context=initial_context)
        finally:
            self._default_runner_adapter.clear_worker_context()

    @property
    def trace(self) -> list[dict]:
        return self._trace_recorder.snapshot()

    @property
    def agents_run(self) -> int:
        with self._lock:
            return self._agents_run

    @property
    def _loop_exits(self) -> list[dict]:
        return self._outcomes.loop_exits_live

    @property
    def _node_failures(self) -> list[dict]:
        return self._outcomes.node_failures_live

    @property
    def _artifacts(self) -> list[dict]:
        return self._outcomes.artifacts_live

    def _walk(self, node_id: str, context: str, *, stop_at: str | None = None) -> str:
        if self._native_flow_library is not None:
            return self._walk_native(node_id, context, stop_at=stop_at)
        return self._walk_python(node_id, context, stop_at=stop_at)

    def _dispatch_fanout(self, node: dict, node_id: str, context: str) -> str:
        from lib.orchestration.fanout_runtime import run_fanout
        return run_fanout(
            node, context, role_runtime=self._role_runtime, emit=self._emit,
            abort_check=self._abort_check, max_parallel=self.max_parallel,
            iteration=self._cur_iteration,
            execution_scope=(self._journal.identity('fanout', node_id, self._cur_iteration)
                             if self._journal is not None else ''),
        )

    def _walk_python(self, node_id, context, *, stop_at=None):
        guard, budget = 0, len(self.nodes) * (self.max_iterations + 2)
        while True:
            if self._abort_check():
                raise _AbortSignal()
            step = _rust_call('engine.walk_step', {
                'nodes': self.nodes, 'fwd': self.fwd,
                'node_id': node_id, 'stop_at': stop_at, 'guard': guard, 'budget': budget,
            })
            action = step['action']
            if action == 'halt':
                return context
            guard, target = step['guard'], step['next']
            node = self.nodes[node_id]
            if action == 'advance':
                node_id = target
            elif action == 'role':
                context, node_id = self._run_role(node, context), target
            elif action == 'subflow':
                context, node_id = self._run_subflow_isolated(node, context), target
            elif action == 'parallel':
                context, node_id = self._run_parallel(node_id, context)
            elif action == 'fanout':
                context, node_id = self._dispatch_fanout(node, node_id, context), target
            elif action == 'loop':
                context, node_id = self._run_loop(node_id, context)
            elif action == 'branch':
                node_id = self._run_branch(node_id, context)
            elif action == 'artifact':
                self._declare_artifact(node)
                node_id = target
            elif action == 'human':
                context, node_id = self._run_human(node, context)
            else:
                logger.warning('[FlowEngine] skipping unknown node %s (kind=%s type=%s)', node_id, step['kind'], step['type'])
                node_id = target

    def _walk_native(self, node_id, context, *, stop_at=None):
        from lib.orchestration.native_flow_contract import SPEC
        actions, graph = SPEC['actions'], self._nav._active()
        with graph.cursor(node_id, stop=stop_at, budget=len(self.nodes) * (self.max_iterations + 2)) as cursor:
            if self._abort_check():
                raise _AbortSignal()
            step = cursor.step()
            while True:
                if self._abort_check():
                    raise _AbortSignal()
                if step.action == actions['halt']:
                    return context
                current, target = graph.name(step.node), graph.name(step.next)
                node = self.nodes[current]
                if step.action == actions['role']:
                    context = self._run_role(node, context)
                elif step.action == actions['subflow']:
                    context = self._run_subflow_isolated(node, context)
                elif step.action == actions['parallel']:
                    context, target = self._run_parallel(current, context)
                elif step.action == actions['fanout']:
                    context = self._dispatch_fanout(node, current, context)
                elif step.action == actions['loop']:
                    context, target = self._run_loop(current, context)
                elif step.action == actions['branch']:
                    target = self._run_branch(current, context)
                elif step.action == actions['artifact']:
                    self._declare_artifact(node)
                elif step.action == actions['human']:
                    context, target = self._run_human(node, context)
                else:
                    logger.warning('[FlowEngine] skipping unknown node %s (kind=%s type=%s)', current, node.get('kind'), node.get('type'))
                if self._abort_check():
                    raise _AbortSignal()
                step = cursor.transition(target)

    def _run_role(self, node: dict, context: str) -> str:
        return self._role_runtime.run(node, context, iteration=self._cur_iteration)

    def _increment_agents_run(self) -> None:
        self._increment_agents_run_by(1)

    def _increment_agents_run_by(self, count: int) -> None:
        with self._lock:
            self._agents_run += max(0, int(count))

    def _set_current_iteration(self, iteration: int) -> None:
        self._cur_iteration = max(0, int(iteration))

    def _run_subflow_isolated(self, node: dict, context: str) -> str:
        try:
            return self._subflow_runtime.run(node, context, iteration=self._cur_iteration)
        except OrchestrationSubflowAborted:
            raise _AbortSignal()

    def _make_isolated_child(self, definition: dict, *, journal=None) -> 'FlowExecutor':
        return FlowExecutor(
            definition, agent_runner=self._injected_runner if self._custom_runner else None,
            on_event=self._on_event, abort_check=self._abort_check,
            max_agents=self.max_agents, max_iterations=self.max_iterations,
            max_parallel=self.max_parallel, **self._default_runner_config.executor_options(),
            subflow_resolver=self._source_resolver, execution_journal=journal,
            native_flow_library=self._native_flow_library, human_gate_ports=self._human_gate_ports,
            human_gate_owner_user_id=self._human_gate_owner_user_id,
            _agent_budget=self._agent_budget, _human_gate_identity=self._human_gate_identity,
            _subflow_depth=self._subflow_depth + 1,
        )

    def _aggregate_iter_producers(self) -> dict:
        return self._progress.aggregate_iteration()

    def _append_deliverables_snapshot(self, context: str) -> str:
        with self._lock:
            in_loop = self._cur_iteration > 0
        return self._progress.append_deliverables_snapshot(context, in_loop=in_loop)

    _iter_producers = _proxy('_progress', 'iteration_snapshot', 'replace_iteration')
    _last_producer_snapshot = _proxy('_progress', 'latest_snapshot', 'replace_latest')
    _node_memory = _proxy('_feedback', 'node_memory_snapshot', 'replace_node_memory')
    _pending_feedback = _proxy('_feedback', 'pending_feedback', 'replace_pending_feedback')
    _pending_directive = _proxy('_feedback', 'pending_directive', 'replace_pending_directive')
    _feedback_history = _proxy('_feedback', 'history_snapshot', 'replace_history')
    _vu_progress = _proxy('_feedback', 'vu_progress_snapshot', 'replace_vu_progress')

    def _run_parallel(self, pid: str, context: str) -> tuple[str, str]:
        try:
            return self._parallel_runtime.run(pid, context)
        except OrchestrationParallelAborted:
            raise _AbortSignal()

    def _run_loop(self, lid: str, context: str) -> tuple[str, str]:
        try:
            return self._loop_runtime.run(lid, context)
        except OrchestrationLoopAborted:
            raise _AbortSignal()

    def _run_replan(self, planner_id: str, context: str, defect: str | None, replan: int) -> str:
        return self._replan_runtime.run(planner_id, context, defect, replan)

    def _run_branch(self, bid: str, context: str) -> str | None:
        return self._branch_runtime.run(bid, context)

    def _declare_artifact(self, node: dict) -> None:
        built = _rust_call('engine.build_artifact_declaration', {'node': node})
        self._outcomes.record_artifact(built['entry'])
        self._emit(built['event'])

    def _run_human(self, node: dict, context: str) -> tuple[str, str | None]:
        if self._journal is None:
            result = self._human_gates.execute(node, context)
        else:
            from dataclasses import asdict
            from lib.orchestration.human_gate_runtime_result import HumanGateRuntimeResult
            result = HumanGateRuntimeResult(**self._journal.call(
                'human', node['id'], self._cur_iteration, [node, context],
                lambda: asdict(self._human_gates.execute(node, context)),
            ))
        if result.aborted:
            raise _AbortSignal()
        return result.context, self._nav.single_next(node.get('id'))

    def _classify_verdict(self, text: str, *, verifier_role: str = '') -> tuple:
        if self._native_flow_library is not None:
            graph = self._nav._active()
            if graph.supports_native_verdict():
                result = graph.classify_verdict(text, verifier_role=verifier_role, loose_fallback=True)
                return result['phase'], result['plan_defect']
        res = _classify_verdict_core(text, verifier_role=verifier_role, loose_fallback=True)
        return res['phase'], res['plan_defect']

    def _default_runner(self, node: dict, context: str, iteration: int, *, before_dispatch=None) -> OrchestrationAgentResult:
        if before_dispatch is not None:
            return self._default_runner_adapter(node, context, iteration, before_dispatch=before_dispatch)
        return self._default_runner_adapter(node, context, iteration)

    def _record(self, node_id, role, output, status, error, elapsed, *, sc_count=0, explore_count=0):
        self._transcript_ledger.record(
            node_id, role, output, status, error, elapsed,
            state_changing=sc_count, exploratory=explore_count,
        )

    def _emit(self, event: dict):
        check_publication()
        if not self._on_event:
            return
        try:
            self._on_event(event)
        except Exception as e:
            from lib.orchestration.graph import FlowEventDeliveryError
            if isinstance(e, (FlowEventDeliveryError, ChildPublicationRevoked)):
                if self._journal is not None:
                    self._journal.revoke()
                raise
            logger.debug('[FlowEngine] on_event sink error: %s', e)


class _AbortSignal(Exception):
    """Internal — unwinds the walk when abort_check fires."""


__all__ = [
    'FlowExecutor', 'FlowExecutionError', 'compile_plan',
    '_TRACE_INPUT_CHARS', '_TRACE_OUTPUT_CHARS',
    '_CARRY_ATTEMPT_CHARS', '_CARRY_FEEDBACK_CHARS',
    '_STUCK_JACCARD', '_PROGRESS_SUMMARY_CHARS',
]
