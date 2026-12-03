"""Bounded read workflows over native adapters, leases and content receipts (Rust-backed)."""

from concurrent.futures import ThreadPoolExecutor
import threading
import time

from lib.agent_core.worker_executor import RecoverableAgentExecutor
from lib.log import get_logger

from . import _rust_bridge, adapters
from .access import is_read_allowed
from .metrics import measure_browser
from .network_evidence import redact_value
from .page import BrowserPage
from .sessions import acquire_browser_lease, release_browser_lease
from .workflow_contract import SESSION_REF_SCHEMA, SESSION_SCHEMA, WORKFLOW_SCHEMA

logger = get_logger(__name__)


def session_status(adapter, runtime):
    from .queue import get_connected_clients
    clients = get_connected_clients(owner_user_id=runtime.owner_user_id)
    client = next((row for row in clients if row['client_id'] == runtime.client_id), None)
    permitted = all(is_read_allowed(runtime.owner_user_id, domain) for domain in adapter.domains)
    health = adapters.adapter_health(adapter, client_id=runtime.client_id) if client else {}
    return _rust_bridge.call('workflow_build_session_status', {
        'owner': str(runtime.owner_user_id), 'device': str(runtime.client_id or ''),
        'profile': str((client or {}).get('profile') or ''), 'site': adapter.id,
        'permitted': bool(permitted), 'has_client': client is not None,
        'healthy': bool(health.get('healthy')), 'missing_capabilities': list(health.get('missing_capabilities') or ()),
        'now': time.time(),
    })


def validate_session(reference, adapter, runtime):
    adapters._validate_value(SESSION_REF_SCHEMA, reference, path='session_ref')
    decoded = _rust_bridge.call('workflow_decode_session_ref', {'reference_b64': str(reference)})
    adapters._validate_value(SESSION_SCHEMA, decoded, path='session_ref')
    current = session_status(adapter, runtime)
    _rust_bridge.call('workflow_verify_session_match', {
        'reference': decoded, 'expected_ref_b64': current.get('session_ref'), 'now': time.time(),
    })


def _validate_workflow(adapter, workflow):
    adapters._validate_value(WORKFLOW_SCHEMA, workflow, path='workflow')
    cmds_meta = {
        c.name: {
            'access': c.access, 'session': c.session, 'window_mode': c.window_mode,
            'input_properties': list((c.input_schema.get('properties') or {}).keys()),
        }
        for c in adapter.commands
    }
    _rust_bridge.call('workflow_validate_structure', {
        'workflow': workflow, 'commands_meta': cmds_meta, 'adapter_id': adapter.id,
    }, sanitize=True)
    for step in workflow['steps']:
        if not step.get('foreach'):
            adapters._validate_params(adapter.command(step['operation']).input_schema, step.get('params', {}))


def execute_workflow(adapter, workflow, runtime):
    _validate_workflow(adapter, workflow)
    started = time.monotonic()
    deadline = started + workflow.get('timeout_s', 120)
    completed, values, stopped, last_start = [], {}, threading.Event(), [None]

    def check_budget():
        cancellation = getattr(runtime, 'cancel_event', None)
        if cancellation is not None and cancellation.is_set():
            raise adapters.AdapterExecutionError('cancelled', 'Browser task cancelled; remaining reads were not started')
        if stopped.is_set() or time.monotonic() >= deadline:
            raise adapters.AdapterExecutionError('timeout', 'Workflow deadline reached; remaining reads were not started')

    def open_page():
        check_budget()
        lease = acquire_browser_lease(
            owner_user_id=runtime.owner_user_id, client_id=runtime.client_id,
            session='ephemeral', timeout=max(1, deadline - time.monotonic()) + 10)
        try:
            return BrowserPage(lease, reuse_tab=True, deadline=deadline, cancel_event=getattr(runtime, 'cancel_event', None))
        except BaseException:
            release_browser_lease(lease, reason='error')
            raise

    def invoke(operation, params, page, collector):
        check_budget()
        command = adapter.command(operation)
        if command.min_interval_s and last_start[0] is not None:
            delay = command.min_interval_s - (time.monotonic() - last_start[0])
            if delay > 0:
                if time.monotonic() + delay >= deadline:
                    raise adapters.AdapterExecutionError('rate_limited', 'Workflow budget cannot fit the site interval', retryable=True)
                wait_until = time.monotonic() + delay
                while time.monotonic() < wait_until:
                    check_budget()
                    stopped.wait(min(0.25, max(0, wait_until - time.monotonic())))
                check_budget()
        last_start[0] = time.monotonic()
        with measure_browser(collector):
            res = adapters.invoke_adapter(
                adapter.id, operation, params, owner_user_id=runtime.owner_user_id,
                client_id=runtime.client_id, _page=page, cancel_event=getattr(runtime, 'cancel_event', None))
        return redact_value(res['result'], max_string_chars=80000)

    def independent(operation, params, collector):
        try:
            with open_page() as own_page:
                return invoke(operation, params, own_page, collector)
        except Exception:
            stopped.set()
            raise

    error = None
    with measure_browser() as timings:
        try:
            with open_page() as page:
                for step in workflow['steps']:
                    check_budget()
                    each = step.get('foreach')
                    calls = (_rust_bridge.call('workflow_expand_foreach', {'step': step, 'previous': values[each['step']]}, sanitize=True)
                             if each else [step.get('params', {})])
                    command = adapter.command(step['operation'])
                    for params in calls:
                        adapters._validate_params(command.input_schema, params)
                    results = []
                    entry = {'id': step['id'], 'status': 'partial', 'result': results, 'completed_items': []}
                    completed.append(entry)
                    parallel = each and each.get('parallelism', len(calls)) > 1 and not command.min_interval_s
                    if parallel and calls:
                        requested = each.get('parallelism')
                        executor = (
                            ThreadPoolExecutor(max_workers=min(requested, len(calls)), thread_name_prefix='browser-workflow')
                            if requested is not None else
                            RecoverableAgentExecutor(
                                max_workers=len(calls), queue_capacity=0, max_abandoned_workers=1,
                                idle_retain_threads=0, thread_name_prefix='browser-workflow', metric_pool='browser-workflow')
                        )
                        with executor as pool:
                            futures = [pool.submit(independent, step['operation'], params, timings) for params in calls]
                            failure = None
                            for idx, future in enumerate(futures):
                                try:
                                    results.append(future.result())
                                    entry['completed_items'].append(idx)
                                except Exception as exc:
                                    from .log_safety import text_for_log
                                    logger.debug('[Browser:Workflow] parallel step failed: %s', redact_value(text_for_log(exc, max_chars=256)))
                                    failure = failure or exc
                            if failure is not None:
                                raise failure
                    else:
                        for idx, params in enumerate(calls):
                            results.append(invoke(step['operation'], params, page, timings))
                            entry['completed_items'].append(idx)
                    value = results if each else results[0]
                    entry.update(status='ok', result=value)
                    values[step['id']] = value
        except Exception as exc:
            from .log_safety import text_for_log
            cancellation = getattr(runtime, 'cancel_event', None)
            code = 'cancelled' if cancellation is not None and cancellation.is_set() else getattr(exc, 'code', 'execution_failed')
            error = {'code': code, 'message': redact_value(text_for_log(exc, max_chars=256)), 'retryable': bool(getattr(exc, 'retryable', False))}
        finally:
            stopped.set()
        return _rust_bridge.call('workflow_build_receipt', {
            'completed': completed, 'error': error, 'requested_steps': len(workflow['steps']),
            'timings_summary': timings.summary(), 'elapsed_ms': round((time.monotonic() - started) * 1000),
        }, sanitize=True)
