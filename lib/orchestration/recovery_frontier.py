"""Reconstruct unfinished agent inputs through the existing Flow interpreter (Rust-backed)."""

from copy import deepcopy
from dataclasses import dataclass

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.continuation import FlowSuspended
from lib.orchestration.engine import FlowExecutor
from lib.orchestration.execution_journal import ExecutionJournal, RecoveryRefused


@dataclass(frozen=True)
class PendingInvocationInput:
    key: str
    input_hash: str
    node: dict
    context: str
    iteration: int
    worker_context: dict | None


def inspect_pending_inputs(definition, *, initial_context, records, pending_agents,
                           maximum_bytes, max_iterations, worker_context_policy='handoff',
                           loop_budget_policy='bounded', abort_check=None,
                           native_flow_library=None, max_parallel=None, parent_task=None):
    if (type(maximum_bytes) is not int or maximum_bytes <= 0
            or not isinstance(pending_agents, dict) or not pending_agents
            or set(records) & set(pending_agents)):
        raise RecoveryRefused('Pending input inspection requires disjoint evidence and explicit bounds')
    pending_agents = deepcopy(pending_agents)
    found, remaining, failures = {}, maximum_bytes, []

    def refuse_effect(*args, **kwargs):
        raise RecoveryRefused('Pending input inspection cannot execute or publish an effect')

    def observe(*, key, kind, inputs, iteration, input_hash, worker_context):
        nonlocal remaining
        inputs_valid = isinstance(inputs, list) and len(inputs) == 2 and isinstance(inputs[0], dict) and isinstance(inputs[1], str)
        retained = dict(
            key=key, input_hash=input_hash, node=(inputs[0] if inputs_valid else None),
            context=(inputs[1] if inputs_valid else None), iteration=iteration, worker_context=worker_context,
        )
        remaining = _rust_call('recovery.validate_pending_observation', {
            'key': key, 'kind': kind, 'input_hash': input_hash,
            'iteration_valid': type(iteration) is int, 'inputs_valid': inputs_valid,
            'expected': pending_agents.get(key), 'already_found': key in found,
            'retained_value': retained, 'remaining_bytes': remaining,
        }, strict_json=True)
        found[key] = deepcopy(PendingInvocationInput(key, input_hash, inputs[0], inputs[1], iteration, worker_context))

    journal = ExecutionJournal(
        refuse_effect, records=records, worker_context_policy=worker_context_policy, unsettled_observer=observe,
    )
    options = {} if max_parallel is None else dict(max_parallel=max_parallel)
    executor = FlowExecutor(
        definition, agent_runner=refuse_effect, parent_task=parent_task, subflow_resolver=refuse_effect,
        execution_journal=journal,
        on_event=lambda e: failures.append(e['type']) if e.get('type') == 'error' else None,
        worker_context_policy=worker_context_policy, max_iterations=max_iterations,
        max_agents=len(records) + len(pending_agents) + 1, loop_budget_policy=loop_budget_policy,
        abort_check=abort_check, native_flow_library=native_flow_library, **options,
    )
    try:
        executor.run(initial_context=initial_context)
    except FlowSuspended:
        pass
    else:
        raise RecoveryRefused('Flow did not suspend at its complete pending input set')
    if failures or journal.abort_requested() or (abort_check is not None and abort_check()):
        raise RecoveryRefused('Pending Flow input inspection was revoked or cancelled')
    journal.verify_consumed()
    if set(found) != set(pending_agents):
        raise RecoveryRefused('Flow did not reach every original pending agent')
    return found
