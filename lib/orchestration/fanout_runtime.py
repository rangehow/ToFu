"""Dynamic Flow expansion on the existing dependency-ready Swarm scheduler.

Expansion is validated and published before any child is submitted. Leaves
use the ordinary role runtime, so budgets, tools, routing, evidence and typed
outcomes are identical to static roles. Existing asynchronous Swarm tools keep
their independent invocation lifetime; this control explicitly joins its DAG.
"""
from __future__ import annotations

import threading
import uuid

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowExecutionError, FlowEventDeliveryError
from lib.orchestration.events import event_preview
from lib.swarm.registry import resolve_spawnable_role
from lib.swarm.types import SubTaskSpec, SubAgentResult


def expansion_specs(text: str, *, maximum: int | None = None) -> list[SubTaskSpec]:
    del maximum
    if not isinstance(text, str):
        raise FlowExecutionError('fanout requires a JSON task array')
    rows = _rust_call('graph.validate_fanout_expansion_specs', {'text': text})
    specs = []
    for row in rows:
        role = row['role']
        if resolve_spawnable_role(role) != role:
            raise FlowExecutionError('fanout requires a registered delegatable role')
        specs.append(SubTaskSpec(
            id=row['id'], role=role, objective=row['objective'],
            context=row['context'], depends_on=row['depends_on'],
            model_override=row['model_override'],
            tools=row['tools'], max_retries=0,
        ))
    return specs


def run_fanout(node: dict, context: str, *, role_runtime, emit, abort_check,
               max_parallel: int, iteration: int, execution_scope: str = '') -> str:
    from lib.swarm.scheduler import StreamingScheduler
    params = node.get('params') or {}
    raw = params.get('specs_json')
    if execution_scope:
        from lib.orchestration.execution_journal import fingerprint
        suffix = fingerprint(execution_scope)[:32]
    else:
        suffix = uuid.uuid4().hex
    scope = f'{node["id"]}:{suffix}'
    if not raw:
        planner = {'id': f'{scope}:planner', 'type': 'role', 'role': 'planner', 'params': {
            'objective': str(params.get('objective') or 'Decompose this work') +
                '\nReturn ONLY a JSON array of tasks with id, role, objective, context, '
                'depends_on. Dependencies reference task ids. '
                'Do not execute tasks. All tools and models remain bounded by inherited authority.',
            'tools': [],
        }}
        planned = role_runtime.run_result(planner, context, iteration=iteration)
        if planned.status != 'completed':
            raise FlowExecutionError('fanout planning did not complete')
        raw = planned.output
    specs = expansion_specs(raw)
    emit({'type': 'fanout_expanded', 'node_id': node['id'], 'execution_id': scope,
          'specs': [spec.to_dict() for spec in specs]})
    failures = []
    suspended = threading.Event()
    statuses = {}
    status_lock = threading.Lock()
    failed_publication = threading.Event()
    nodes = {spec.id: {'id': f'{scope}:{spec.id}', 'type': 'role', 'role': spec.role,
                      'params': {'objective': spec.objective,
                                 **({'model_override': spec.model_override} if spec.model_override else {}),
                                 **({'tools': spec.tools} if spec.tools is not None else {})}} for spec in specs}

    class RoleAgent:
        def __init__(self, spec):
            self.spec = spec
            self.messages = []

        def run(self):
            with status_lock:
                failed_dependencies = [dep for dep in self.spec.depends_on
                                       if statuses.get(dep) != 'completed']
            if failed_dependencies:
                with status_lock:
                    statuses[self.spec.id] = 'failed'
                return SubAgentResult(status='failed', error_message=
                    'Required dependencies did not complete: ' + ', '.join(failed_dependencies))
            dependency_context = '\n'.join(str(message.get('content') or '') for message in self.messages)
            try:
                result = role_runtime.run_result(
                    {**nodes[self.spec.id], '_runtimeAbortCheck':
                     lambda: failed_publication.is_set() or abort_check()}, '\n\n'.join(filter(None, (
                        context, self.spec.context, dependency_context))), iteration=iteration)
            except FlowSuspended:
                # Release this scheduler worker so other independent members
                # can reach their boundary. No journal result is fabricated.
                suspended.set()
                with status_lock:
                    statuses[self.spec.id] = 'cancelled'
                return SubAgentResult(status='cancelled')
            except FlowEventDeliveryError as exc:
                failures.append(exc)
                failed_publication.set()
                raise
            with status_lock:
                statuses[self.spec.id] = result.status
            return SubAgentResult(status=result.status, final_answer=result.output,
                                  error_message=result.error)

    from lib.orchestration.continuation import FlowSuspended
    scheduler = StreamingScheduler(agent_factory=RoleAgent,
        max_parallel=max_parallel, default_retries=0,
        abort_check=lambda: failed_publication.is_set() or abort_check())
    try:
        admitted = scheduler.add_specs(specs)
        if len(admitted) != len(specs):
            raise FlowExecutionError('fanout tasks must have distinct objectives')
        results = scheduler.run_until_idle()
        if failures:
            raise failures[0]
        if suspended.is_set():
            raise FlowSuspended()
        if len(results) != len(specs) or any(result.status != 'completed' for _, result in results):
            raise FlowExecutionError('fanout did not complete every dependency')
        outputs = {spec.id: result.final_answer for spec, result in results}
        output = '\n\n'.join(f'[{spec.id}]\n{outputs[spec.id]}' for spec in specs)
        emit({'type': 'fanout_complete', 'node_id': node['id'], 'execution_id': scope,
              'output': event_preview(output), 'status': 'completed'})
        return '\n\n'.join(filter(None, (context, output)))
    finally:
        failed_publication.set()
        scheduler.shutdown(require_quiescence=True)
