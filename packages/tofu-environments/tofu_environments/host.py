"""Optional Tofu entry point. Public SDK modules never import the host."""
from __future__ import annotations
from contextlib import ExitStack
from importlib.metadata import entry_points
import json
from threading import RLock
from .contracts import Actor, EnvironmentError, seal, _rpc
from .jobs import JobService
from .repository import HostRepository, MANIFEST
from .service import EnvironmentService

_SERVICE = None
_JOB_SERVICE = None
_PROVIDER_CONTEXT = {}
_LOCK = RLock()


def configure(service):
    global _SERVICE
    with _LOCK: _SERVICE = service


def configure_jobs(service):
    """Trusted embedding injection; never callable through model arguments."""
    global _JOB_SERVICE
    with _LOCK: _JOB_SERVICE = service


def configure_provider_context(**context):
    """Trusted application setup only; never exposed as a model tool."""
    with _LOCK:
        _PROVIDER_CONTEXT.clear()
        _PROVIDER_CONTEXT.update(context)


def configured_compute_providers():
    """Return explicitly configured provider IDs without loading providers."""
    with _LOCK:
        return tuple(_PROVIDER_CONTEXT.get('compute_provider_ids') or ())


def read_compute_catalog(actor, provider, *, cancelled=lambda: False):
    """Request-owned read port; the host retains composition and teardown."""
    with _LOCK:
        service = _JOB_SERVICE
        enabled = tuple(_PROVIDER_CONTEXT.get('compute_provider_ids') or ())
    if service is None and provider not in enabled:
        raise EnvironmentError('provider_unavailable', 'Configure an owner-bound compute provider to view live resources')
    with ExitStack() as lifecycle:
        task = {'_userId': actor.owner_id, '_tenantId': actor.tenant_id}
        service = service or _default_service(task, jobs=True, lifecycle=lifecycle, cancelled=cancelled)
        if cancelled():
            raise InterruptedError('Resource read cancelled')
        result = service.catalog(actor, provider)
        if cancelled():
            raise InterruptedError('Resource read cancelled')
        return result


def _capacity_defaults(observation):
    """Volume-bounded context and the runner's fixed output maximum."""
    return _rpc('environments.host_capacity_defaults', {'disk_free_mb': observation.disk_free_mb})


def _default_service(task, *, jobs=False, lifecycle=None, cancelled=None):
    from lib.storage import get_storage_client
    from runtime_guards import probe_system_resources
    get_storage_client(write=True).command("plugin.register", {"manifest": MANIFEST},
        "environment-manifest-v1", deadline=15)
    observation = probe_system_resources()
    with _LOCK: context = dict(_PROVIDER_CONTEXT)
    for name, value in _capacity_defaults(observation).items():
        context.setdefault(name, value)
    context["cancelled"] = cancelled or (lambda: bool(task.get('abort') or task.get('_abort')))
    repository = HostRepository(get_storage_client)
    context['repository'] = repository
    if lifecycle is not None:
        context['register_cleanup'] = lifecycle.callback
    def resolve(actor, provider_id):
        if provider_id == "docker" and not jobs:
            from .docker import DockerProvider
            from .command import CommandRunner
            return DockerProvider(CommandRunner(output_limit=context['output_limit'], cancelled=context['cancelled']),
                                  context_byte_limit=context['context_byte_limit'], context_file_limit=context['context_file_limit'])
        group = "tofu.compute_providers" if jobs else "tofu.environment_providers"
        found = [ep for ep in entry_points(group=group) if ep.name == provider_id]
        if len(found) != 1:
            raise EnvironmentError("provider_unavailable", "Provider must be installed explicitly and uniquely")
        try:
            return found[0].load()(actor, context)
        except ImportError as exc:
            dist = getattr(found[0], "dist", None)
            source = f"{dist.name} {dist.version}" if dist is not None else found[0].value
            raise EnvironmentError("provider_unavailable",
                f"Provider {provider_id} from {source} cannot load: {type(exc).__name__}: {exc}") from exc
    return (JobService if jobs else EnvironmentService)(repository, resolve)


def _schemas(context, *, prefix=None):
    """Only configured provider families contribute executable schemas."""
    with _LOCK:
        env_ready = _SERVICE is not None or bool(_PROVIDER_CONTEXT.get('environment_provider_ids'))
        jobs_ready = _JOB_SERVICE is not None or bool(_PROVIDER_CONTEXT.get('compute_provider_ids'))
    return _rpc('environments.host_filter_schemas', {
        'owner_user_id': context.owner_user_id, 'env_ready': env_ready, 'jobs_ready': jobs_ready,
        'project_ready': bool(getattr(context, 'project_ready', False)), 'prefix': prefix,
    })


def _environment_schemas(context):
    return _schemas(context, prefix='environment_')


def _compute_schemas(context):
    return _schemas(context, prefix='compute_')


def _collect_into_project(service, actor, operation_id):
    """Host-owned fresh destination; model arguments never select filesystem paths."""
    from pathlib import Path
    import shutil
    import tempfile
    root = Path(actor.project_root)
    if not actor.project_root or not root.is_dir() or root.is_symlink():
        raise EnvironmentError('project_required', 'Collection requires an explicit real project directory')
    destination = tempfile.mkdtemp(prefix='.tofu-compute-result-', dir=root)
    try:
        return service.collect(actor, operation_id, destination)
    except BaseException:
        shutil.rmtree(destination)
        raise


def _handler(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.identity import require_user_id
    owner = require_user_id(task.get('_userId'), context='environment tool')
    actor = Actor(owner, str(task.get('_tenantId') or ''), project_path if project_enabled else '')
    with _LOCK:
        service, job_service = _SERVICE, _JOB_SERVICE
    lifecycle = ExitStack()
    try:
        if fn_name.startswith('compute_'):
            job_service = job_service or _default_service(task, jobs=True, lifecycle=lifecycle)
            if fn_name == 'compute_catalog':
                result = job_service.catalog(actor, fn_args['provider'])
            elif fn_name == 'compute_plan':
                result = job_service.plan(actor, fn_args['provider'], fn_args['spec'], fn_args['request_id'])
            elif fn_name in {'compute_submit', 'compute_cancel'}:
                from lib.tasks_pkg.tool_dispatch._approval import consume_approval_receipt
                approved = consume_approval_receipt(task, fn_name, tc_id, fn_args)
                if seal(fn_args['plan']) != fn_args['plan_hash']:
                    raise EnvironmentError('approval_scope_changed', 'Compute preview does not match plan seal')
                action = job_service.cancel if fn_name == 'compute_cancel' else job_service.submit
                result = action(actor, fn_args['operation_id'], fn_args['plan_hash'], lambda *_: approved)
            elif fn_name == 'compute_collect':
                result = _collect_into_project(job_service, actor, fn_args['operation_id'])
            elif fn_name == 'compute_status':
                result = job_service.status(actor, fn_args['operation_id'])
            else:
                raise EnvironmentError('unknown_tool', 'Unknown compute operation')
        elif fn_name == 'environment_providers':
            result = {"providers": [{"id": "docker", "authentication": "local configured daemon"}] +
                      [{"id": ep.name, "authentication": "owner-bound provider credentials"} for ep in entry_points(group="tofu.environment_providers")],
                      "compute_providers": [{"id": ep.name, "authentication": "owner-bound provider credentials"} for ep in entry_points(group="tofu.compute_providers")]}
        else:
            service = service or _default_service(task, lifecycle=lifecycle)
            if fn_name == 'environment_catalog':
                result = service.catalog(actor, fn_args['provider'], fn_args['project'], fn_args.get('query', ''))
            elif fn_name == 'environment_plan':
                result = service.plan(actor, fn_args['provider'], fn_args['spec'], fn_args['request_id'])
            elif fn_name == 'environment_apply':
                from lib.tasks_pkg.tool_dispatch._approval import consume_approval_receipt
                approved = consume_approval_receipt(task, fn_name, tc_id, fn_args)
                result = service.apply(actor, fn_args['operation_id'], fn_args['plan_hash'], lambda *_: approved, approved_plan=fn_args['plan'])
            else:
                result = service.status(actor, fn_args['operation_id'])
        content = json.dumps({"ok": True, **result}, ensure_ascii=False, allow_nan=False)
    except EnvironmentError as exc:
        content = json.dumps({"ok": False, "code": exc.code, "error": str(exc), "uncertain": exc.uncertain}, ensure_ascii=False)
    finally:
        lifecycle.close()
    return tc_id, content, False


def _register_family(register_tool_spec, kind, schemas_fn):
    from lib.tools.registry import ToolSpec
    spec = _rpc('environments.host_tool_specs', {'kind': kind})
    register_tool_spec(ToolSpec(
        spec['name'], schemas_fn, provides=frozenset(spec['provides']), handler=_handler,
        category=spec['category'], description=spec['description'], gate=spec['gate'],
        write_tools=frozenset(spec['write_tools']), confirmation_tools=frozenset(spec['confirmation_tools']),
        auto_approval_tools=frozenset(spec['auto_approval_tools']),
        cacheable_tools=frozenset(spec['cacheable_tools']),
        discovery_policy=spec['discovery_policy'], timeout_ms_by_name=spec['timeout_ms_by_name']))


def register(register_tool_spec):
    """Explicit legacy native environment adapter; MCP is the platform entry."""
    _register_family(register_tool_spec, 'environments', _environment_schemas)


def register_compute(register_tool_spec):
    """Explicit legacy native compute adapter, independent of environments."""
    _register_family(register_tool_spec, 'compute', _compute_schemas)
