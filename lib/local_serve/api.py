"""lib/local_serve/api.py — Orchestration facade for managed local serving (Rust-backed policy)."""

from __future__ import annotations

import threading

from lib.identity import PERSONAL_USER_ID, require_user_id
from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

from . import _catalog as catalog
from . import _probe as probe
from . import _process as proc
from . import _register as register
from . import _store as store
from ._plan import plan_launch

logger = get_logger(__name__)

__all__ = ['prepare', 'create_deployment', 'start_deployment',
           'start_deployment_async', 'deployment_inflight',
           'stop_deployment', 'remove_deployment', 'deployment_status',
           'list_deployments', 'recommend']

_start_lock = threading.Lock()
_inflight: set = set()


def _personal_owner(owner_user_id: int) -> int:
    owner = require_user_id(owner_user_id, context='managed local deployment owner')
    from runtime_guards import load_deployment_configuration

    res = _rust_call('local_serve.api_check_personal_owner', {
        'owner_user_id': owner, 'personal_user_id': PERSONAL_USER_ID,
        'mode': str(load_deployment_configuration().mode),
    })
    return int(res['owner'])


def _owned_instance(instance_id: str, owner_user_id: int) -> dict | None:
    owner = _personal_owner(owner_user_id)
    record = store.get_instance(instance_id)
    if record is None:
        return None
    decision = _rust_call('local_serve.api_evaluate_row_owner', {'record': record, 'owner': owner})
    if decision['action'] == 'stamp':
        return store.update_fields(instance_id, owner_user_id=owner) or record
    return record if decision['action'] == 'allow' else None


def _require_owned(instance_id: str, owner_user_id: int, not_found: str) -> tuple[dict | None, dict | None]:
    try:
        record = _owned_instance(instance_id, owner_user_id)
    except (TypeError, ValueError) as exc:
        return None, {'ok': False, 'error': str(exc)}
    if record is None:
        return None, {'ok': False, 'error': not_found % instance_id}
    return record, None


def deployment_inflight(instance_id: str) -> bool:
    with _start_lock:
        return instance_id in _inflight


def prepare(model_path: str, *, engine: str | None = None) -> dict:
    """Inspect a model path and compute the launch plan. Read-only."""
    inspection = probe.inspect_model_path(model_path)
    if inspection.get('format') not in ('hf', 'gguf'):
        return _rust_call('local_serve.api_prepare_response', {'inspection': inspection})
    hardware = probe.probe_hardware()
    try:
        port = proc.allocate_port()
    except OSError as exc:
        return _rust_call('local_serve.api_prepare_response', {
            'inspection': inspection, 'hardware': hardware, 'port_error': str(exc),
        })
    if port is None:
        return _rust_call('local_serve.api_prepare_response', {
            'inspection': inspection, 'hardware': hardware, 'no_port': True,
        })
    plan = plan_launch(inspection, hardware, engine=engine, port=port)
    return _rust_call('local_serve.api_prepare_response', {
        'inspection': inspection, 'hardware': hardware, 'plan': plan,
    })


def recommend(purpose: str | None = None, *, limit: int = 6) -> dict:
    """Probe hardware and rank the curated open-model catalog. Read-only."""
    hardware = probe.probe_hardware()
    candidates = catalog.evaluate_hardware(hardware, purpose=purpose, limit=limit)
    return {'ok': True, 'hardware': hardware, 'purpose': purpose or '',
            'candidates': candidates,
            'cloud_alternative': catalog.cloud_alternative(hardware, candidates)}


def create_deployment(model_path: str, *, owner_user_id: int,
                      tenant_id: str = '', engine: str | None = None) -> dict:
    """prepare() + persist a 'planned' ledger row the user can approve."""
    try:
        owner_user_id = _personal_owner(owner_user_id)
    except (TypeError, ValueError) as exc:
        return {'ok': False, 'stage': 'owner', 'error': str(exc)}
    prep = prepare(model_path, engine=engine)
    if not prep.get('ok'):
        return prep
    plan = prep['plan']
    instance_id = _rust_call('local_serve.api_instance_id_for_plan', {'plan': plan})
    built = _rust_call('local_serve.api_build_planned_record', {
        'plan': plan, 'instance_id': instance_id,
        'owner_user_id': int(owner_user_id), 'tenant_id': str(tenant_id or ''),
        'existing': store.get_instance(instance_id),
    })
    if not built.get('ok'):
        return built
    return {'ok': True, 'instance': store.upsert_instance(built['record']), 'plan': plan,
            'inspection': prep['inspection'], 'hardware': prep['hardware']}


def start_deployment(instance_id: str, *, owner_user_id: int,
                     log=None, **process_kwargs) -> dict:
    """Install the engine, run the server, register the provider."""
    _, err = _require_owned(instance_id, owner_user_id, '未知或无权访问的实例: %s')
    if err:
        return err
    result = proc.start_instance(instance_id, log=log, **process_kwargs)
    if not result.get('ok'):
        return result
    reg = register.register_instance(result)
    if not reg.get('ok'):
        store.update_fields(instance_id, last_error=reg.get('error'))
        return {**store.get_instance(instance_id), 'ok': False}
    store.update_fields(instance_id, provider_id=reg['provider_id'])
    return {'ok': True, **(store.get_instance(instance_id) or {}),
            'provider_id': reg['provider_id'], 'n_models': reg['n_models']}


def start_deployment_async(instance_id: str, *, owner_user_id: int, **kwargs) -> dict:
    """Kick off :func:`start_deployment` on a daemon thread."""
    record, err = _require_owned(instance_id, owner_user_id, '未知实例: %s')
    if err:
        return err
    if record.get('status') == 'running' and record.get('pid'):
        return {'ok': True, 'started': False, 'already_running': True, **record}
    with _start_lock:
        if instance_id in _inflight:
            return {'ok': False, 'error': '该实例正在部署流程中，请用 local_serve_status 查看进度'}
        _inflight.add(instance_id)

    def _run():
        try:
            start_deployment(instance_id, owner_user_id=owner_user_id, **kwargs)
        except Exception as e:
            logger.exception('[LocalServe] async deploy crashed: %s', e)
            store.update_fields(instance_id, status='failed', last_error='部署线程异常: %s' % e)
        finally:
            with _start_lock:
                _inflight.discard(instance_id)

    threading.Thread(target=_run, daemon=True, name='local-serve-%s' % instance_id).start()
    return {'ok': True, 'started': True, 'instance_id': instance_id}


def deployment_status(instance_id: str, *, owner_user_id: int, **kwargs) -> dict:
    _, err = _require_owned(instance_id, owner_user_id, '未知或无权访问的实例: %s')
    if err:
        return err
    reconciled = _rust_call('local_serve.api_reconcile_deployment_status', {
        'status': proc.status_instance(instance_id, **kwargs),
        'inflight': deployment_inflight(instance_id),
    })
    if reconciled['reconcile_orphan']:
        store.update_fields(instance_id, status='failed', last_error=reconciled['orphan_error'])
    return reconciled['status']


def stop_deployment(instance_id: str, *, owner_user_id: int, **kwargs) -> dict:
    _, err = _require_owned(instance_id, owner_user_id, '未知或无权访问的实例: %s')
    return err if err else proc.stop_instance(instance_id, **kwargs)


def list_deployments(*, owner_user_id: int) -> dict:
    try:
        owner = _personal_owner(owner_user_id)
    except (TypeError, ValueError) as exc:
        return {'ok': False, 'error': str(exc), 'instances': []}
    instances = [
        owned for row in store.list_instances()
        if (owned := _owned_instance(str(row.get('id') or ''), owner)) is not None
    ]
    return _rust_call('local_serve.api_list_deployments_response', {'instances': instances})


def remove_deployment(instance_id: str, *, owner_user_id: int) -> dict:
    record, err = _require_owned(instance_id, owner_user_id, '未知实例: %s')
    if err:
        return err
    if deployment_inflight(instance_id):
        return {'ok': False, 'error': '该实例正在部署流程中；请先等待部署结束或失败'}
    if record.get('pid'):
        proc.stop_instance(instance_id)
    unreg = register.unregister_instance(record)
    store.remove_instance(instance_id)
    return {'ok': True, 'unregistered': unreg.get('ok', False)}
