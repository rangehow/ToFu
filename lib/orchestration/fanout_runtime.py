"""Dynamic Flow expansion on the existing dependency-ready Swarm scheduler (Rust-backed)."""

from __future__ import annotations

import threading
import uuid

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowEventDeliveryError, FlowExecutionError
from lib.swarm.registry import resolve_spawnable_role
from lib.swarm.types import SubAgentResult, SubTaskSpec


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
            id=row['id'], role=role, objective=row['objective'], context=row['context'],
            depends_on=row['depends_on'], model_override=row['model_override'],
            tools=row['tools'], max_retries=0,
        ))
    return specs


def run_fanout(node: dict, context: str, *, role_runtime, emit, abort_check,
               max_parallel: int, iteration: int, execution_scope: str = '') -> str:
    from lib.orchestration.continuation import FlowSuspended
    from lib.swarm.scheduler import StreamingScheduler

    prep = _rust_call('engine.fanout_prepare', {
        'node': node, 'execution_scope': execution_scope or '', 'fallback_suffix': uuid.uuid4().hex,
    })
    scope, raw = prep['scope'], prep['raw']
    if prep['planner_node'] is not None:
        planned = role_runtime.run_result(prep['planner_node'], context, iteration=iteration)
        if planned.status != 'completed':
            raise FlowExecutionError('fanout planning did not complete')
        raw = planned.output
    specs = expansion_specs(raw)
    spec_dicts = [spec.to_dict() for spec in specs]
    emit({'type': 'fanout_expanded', 'node_id': node['id'], 'execution_id': scope, 'specs': spec_dicts})
    nodes = _rust_call('engine.fanout_build_nodes', {'scope': scope, 'specs': spec_dicts})

    failures, statuses = [], {}
    suspended, failed_publication, status_lock = threading.Event(), threading.Event(), threading.Lock()

    class RoleAgent:
        def __init__(self, spec):
            self.spec, self.messages = spec, []

        def run(self):
            with status_lock:
                failed_deps = [d for d in self.spec.depends_on if statuses.get(d) != 'completed']
            if failed_deps:
                with status_lock:
                    statuses[self.spec.id] = 'failed'
                return SubAgentResult(status='failed', error_message='Required dependencies did not complete: ' + ', '.join(failed_deps))
            dep_ctx = '\n'.join(str(m.get('content') or '') for m in self.messages)
            try:
                result = role_runtime.run_result(
                    {**nodes[self.spec.id], '_runtimeAbortCheck': lambda: failed_publication.is_set() or abort_check()},
                    '\n\n'.join(filter(None, (context, self.spec.context, dep_ctx))), iteration=iteration,
                )
            except FlowSuspended:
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
            return SubAgentResult(status=result.status, final_answer=result.output, error_message=result.error)

    scheduler = StreamingScheduler(
        agent_factory=RoleAgent, max_parallel=max_parallel, default_retries=0,
        abort_check=lambda: failed_publication.is_set() or abort_check(),
    )
    try:
        if len(scheduler.add_specs(specs)) != len(specs):
            raise FlowExecutionError('fanout tasks must have distinct objectives')
        results = scheduler.run_until_idle()
        if failures:
            raise failures[0]
        if suspended.is_set():
            raise FlowSuspended()
        if len(results) != len(specs) or any(r.status != 'completed' for _, r in results):
            raise FlowExecutionError('fanout did not complete every dependency')
        fin = _rust_call('engine.fanout_finalize', {
            'node_id': node['id'], 'scope': scope, 'context': context,
            'spec_ids': [s.id for s in specs],
            'outputs': {s.id: r.final_answer for s, r in results},
        })
        emit(fin['complete_event'])
        return fin['next_context']
    finally:
        failed_publication.set()
        scheduler.shutdown(require_quiescence=True)
