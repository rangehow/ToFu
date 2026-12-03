"""Worker-free durable human continuation over the run's existing event log (Rust-backed)."""

from __future__ import annotations

import time
import uuid

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.execution_journal import read_journal
from lib.orchestration.graph import FlowEventDeliveryError


class FlowSuspended(BaseException):
    """Control transfer, deliberately not an ordinary node failure."""


def human_request(run_id, key, inputs, digest):
    node, context = inputs
    return _rust_call('continuation.build_human_request', {
        'run_id': run_id, 'key': key, 'node': node, 'context': context,
        'digest': digest, 'now_ts': time.time(),
    })


def history(runs, run_id, *, keep=None):
    events, cursor = [], 0
    while True:
        page = runs.replay(run_id, cursor)
        if page is None or page.cursor_reset:
            raise FlowEventDeliveryError('Continuation history is unavailable')
        events.extend(e for e in page.events if keep is None or keep(e))
        if page.caught_up:
            return events, page.next_cursor
        if page.next_cursor <= cursor:
            raise FlowEventDeliveryError('Continuation cursor did not advance')
        cursor = page.next_cursor


def suspend(runs, run_id, journal, runtime, task_id):
    if journal.abort_requested():
        raise FlowEventDeliveryError('Cannot suspend after an uncommitted effect')
    pending = journal.pending_humans()
    if not pending:
        raise FlowEventDeliveryError('Suspension has no pending human decision')
    request = pending[0]
    _, cursor = history(runs, run_id, keep=lambda _: False)
    if not runs.project_event(run_id, cursor, request, 'paused'):
        raise FlowEventDeliveryError('Could not persist human continuation')
    runtime.append_event(task_id, {k: v for k, v in request.items() if k != 'continuation'})
    runtime.finish(task_id, result={'suspended': True, 'run_id': run_id})


def resolve(runs, runtime, resolver_provider, request_id, answer, *, owner_user_id, mode):
    from lib.human_gate_contract import MAX_HUMAN_GATE_RESPONSE_LENGTH
    from lib.orchestration.execution_journal import JOURNAL_EVENTS
    from lib.orchestration.runtime_service import spawn_runtime_flow

    if mode == 'input' and not isinstance(answer, str):
        raise ValueError('Invalid human input response')
    parsed = _rust_call('continuation.parse_resolve_args', {
        'request_id': request_id, 'answer': answer, 'mode': mode,
        'max_len': MAX_HUMAN_GATE_RESPONSE_LENGTH,
    })
    if parsed['status'] == 'not_durable':
        return None
    if parsed['status'] != 'ok':
        return False
    run_id = parsed['run_id']
    run = runs.get_execution_snapshot(run_id)
    if run is None:
        return False
    events, cursor = history(runs, run_id, keep=lambda e: e.get('type') in JOURNAL_EVENTS or e.get('request_id') == request_id)
    plan = _rust_call('continuation.plan_resolution', {
        'request_id': request_id, 'answer': answer, 'mode': mode,
        'run_status': str(run.get('status') or ''), 'events': events,
        'now_ts': time.time(), 'claim_hex': uuid.uuid4().hex,
    })
    if plan['action'] == 'return':
        return bool(plan['value'])

    records, parent = read_journal(events, definition=run['definition'], initial_context=run.get('input', ''))
    if parent:
        raise FlowEventDeliveryError('Continuation seed has no local authority')
    if not runs.claim_event(run_id, cursor, plan['claim'], 'running'):
        latest, _ = history(runs, run_id)
        return any(e.get('decision_request_id') == request_id and e.get('decision_answer') == answer for e in latest)
    records[plan['key']] = plan['record']
    generation = plan['generation']
    try:
        spawn_runtime_flow(
            runtime, run['definition'], owner_user_id=owner_user_id, task_id=generation,
            durable_run_id=run_id, continuation=True, sequence_offset=cursor + 1,
            initial_context=run.get('input', ''), durable_runs=runs, recovery_records=records,
            resolved_request=plan['resolved_request'], subflow_resolver_provider=resolver_provider,
        )
    except Exception as exc:
        from lib.error_envelope import make_envelope
        from lib.orchestration.durable_projection import DurableRunProjection
        error = make_envelope(
            'worker_lost', message='Continuation worker could not start', detail=str(exc),
            source='orchestration.continuation', context='human decision handoff', retryable=False,
        )
        DurableRunProjection(runs, run_id).record_error(error)
        try:
            runtime.finish(generation, error=error, error_context='human decision handoff')
        except Exception:
            from lib.log import get_logger
            get_logger(__name__).exception('Continuation runtime cleanup failed: %s', generation)
        raise
    return True


def expire_wait(persistence, run):
    if run is None or run.get('status') != 'paused':
        return run
    run_id = run['id']
    boundary = persistence.get_event_page(run_id, (1 << 53) - 1).next_cursor
    if not boundary:
        return run
    page = persistence.get_event_page(run_id, boundary - 1)
    if not page.caught_up or not page.events:
        return run
    plan = _rust_call('continuation.plan_expire_wait', {'last_event': page.events[-1], 'now_ts': time.time()})
    if plan['action'] == 'noop':
        return run
    if plan['action'] == 'claim_and_update':
        if not persistence.claim_event(run_id, page.next_cursor, plan['event'], 'paused'):
            return persistence.get_run(run_id)
    persistence.update_status(run_id, 'aborted')
    current = persistence.get_run(run_id)
    if current and current.get('status') == 'paused':
        raise FlowEventDeliveryError('Could not settle expired human continuation')
    return current
