"""One application-owned service for all qualified durable invocation kinds."""

import threading, time, uuid

from lib.error_envelope import _rust_bridge as _bridge
from lib.identity import PrincipalContext
from .runtime_policy import runtime_policy

_composition_lock = threading.Lock()
CLAIM_GATE_EXTENSION = 'tofu_execution_claim_gate'


def _storage(*, write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def create_service(*, client_factory=_storage, registry=None, max_workers=None, now_ms=None, environ=None, application=None):
    from runtime_guards import UNLIMITED, resolve_resource_budget
    from lib.automations.worker_registration import registrations
    from lib.conversation_sync.worker_execution import conversation_registration
    from lib.durable_worker.service import DurableWorkerService
    from lib.storage.worker_wake import StorageWorkerWakeSource
    policy = runtime_policy()
    max_workers = resolve_resource_budget(policy['capacityResource'], environ, maximum=UNLIMITED) if max_workers is None else max_workers
    now_ms = (lambda: time.time_ns() // 1_000_000) if now_ms is None else now_ms
    kinds = (*registrations(client_factory=client_factory, registry=registry, now_ms=now_ms, policy=policy),
             conversation_registration(application=application))
    control = PrincipalContext.system(subject_id='durable-worker:' + uuid.uuid4().hex, scopes={policy['controlScope']})
    gate = (getattr(application, 'extensions', None) or {}).get(CLAIM_GATE_EXTENSION)
    service = DurableWorkerService(principal=control, client_factory=client_factory, registrations=kinds, max_workers=max_workers,
                                   now_ms=now_ms, policy=policy, wake_source=StorageWorkerWakeSource(client_factory, policy), claim_gate=gate)
    if gate is not None:
        gate.bind(service.wake)
    return service


def ensure_workers_started(app, *, environ=None):
    key = runtime_policy()['extensionKey']
    with _composition_lock:
        shutdown = app.extensions.get('tofu_shutdown_requested')
        stopping = bool(shutdown is not None and shutdown.is_set())
        service = None if stopping else app.extensions.get(key)
        if _bridge.call('dw_runtime_ensure_plan', {'shutdown_requested': stopping,
                        'current_state': None if service is None else service.snapshot()['state']})['need_create']:
            service = app.extensions[key] = create_service(environ=environ, application=app)
    return service.start()


def stop_workers(app):
    with _composition_lock:
        service = app.extensions.get(runtime_policy()['extensionKey'])
    if service is not None:
        service.stop()
