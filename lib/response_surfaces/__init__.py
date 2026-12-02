"""Read-only live projections for native response components (pure logic Rust-backed)."""

from datetime import datetime, timezone

from lib.error_envelope import BadRequest
from lib.server_boot._tail_bridge import call as _tail_call


def _call_rs(op: str, payload: dict, *, sanitize: bool = False, strict: bool = True):
    try:
        return _tail_call(op, payload, sanitize=sanitize, strict=strict)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', None) == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field')) from None
        raise


def resolve_scope(scope, *, user_id):
    from lib.identity import require_user_id
    require_user_id(user_id, context='response surface')
    _call_rs('response_surfaces.validate_scope_shape', {'scope': scope}, sanitize=True, strict=False)
    from lib.turn_lifecycle import get_attempt, get_turn
    turn = get_turn(scope['conversationId'], scope['turnId'], user_id=user_id)
    attempt = get_attempt(turn['currentAttemptId'], user_id=user_id, include_execution_config=True)
    config = attempt.get('config') or {}
    return str(config.get('projectPath') or '') if config.get('projectEnabled') else ''


def read_catalog(provider, *, user_id, tenant_id, project_path, cancelled):
    from tofu_environments import host
    from tofu_environments.contracts import Actor
    return host.read_compute_catalog(Actor(user_id, tenant_id, project_path), provider, cancelled=cancelled)


def resource_snapshot(catalog):
    return _call_rs(
        'response_surfaces.build_resource_snapshot',
        {'catalog': catalog, 'fetched_at': datetime.now(timezone.utc).isoformat()},
    )


def available_providers(scope, *, user_id):
    resolve_scope(scope, user_id=user_id)
    try:
        from tofu_environments import host
    except ImportError:
        native = ()
    else:
        native = host.configured_compute_providers()
    from lib.response_surfaces.mcp import providers
    filtered = _call_rs(
        'response_surfaces.filter_native_providers',
        {'native': list(native)},
        sanitize=True,
        strict=False,
    )
    return {'providers': filtered + providers(user_id)}


def read_resources(scope, provider, *, user_id, tenant_id='', cancelled=lambda: False, connection=None, queue=None):
    _call_rs(
        'response_surfaces.validate_read_resources_args',
        {'provider': provider, 'has_connection': connection is not None, 'has_queue': queue is not None},
        sanitize=True,
        strict=False,
    )
    project = resolve_scope(scope, user_id=user_id)
    if connection is not None:
        from lib.response_surfaces.mcp import read_catalog as read_mcp
        catalog = read_mcp(connection, provider, user_id=user_id, cancelled=cancelled, queue=queue)
    else:
        catalog = read_catalog(provider, user_id=user_id, tenant_id=tenant_id, project_path=project, cancelled=cancelled)
    if resolve_scope(scope, user_id=user_id) != project:
        raise PermissionError('Surface context changed')
    return {'version': 1, 'provider': provider, 'snapshot': resource_snapshot(catalog)}
