"""Read-only MCP catalog/queue bridge scoped to authenticated owner (pure logic Rust-backed)."""

from jsonschema import Draft202012Validator

from lib.error_envelope import BadRequest
from lib.server_boot._tail_bridge import call as _tail_call


def _call_mcp(op: str, payload: dict):
    try:
        return _tail_call(op, payload, sanitize=True, strict=False)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', None) == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field')) from None
        raise


def _tools(user_id):
    from lib.mcp.client import get_bridge
    bridge = get_bridge(user_id)
    _version, rows = bridge.get_tool_catalog_projection()
    safety = bridge.get_tool_safety()
    return bridge, _call_mcp('response_surfaces.mcp_filter_tools', {'rows': list(rows), 'safety': dict(safety)})


def providers(user_id):
    _bridge, rows = _tools(user_id)
    return _call_mcp('response_surfaces.mcp_extract_providers', {'rows': rows})


def read_catalog(connection, provider, *, user_id, cancelled, queue=None):
    bridge, rows = _tools(user_id)
    sel = _call_mcp(
        'response_surfaces.mcp_select_tool',
        {'connection': connection, 'provider': provider, 'queue': queue, 'rows': rows},
    )
    name, operation, arguments = sel['namespaced_name'], sel['operation'], sel['arguments']
    info = bridge.get_tool_info(name)
    if not info or info.get('tool_name') != operation or bridge.get_tool_safety().get(name) is not True:
        raise PermissionError('Compute catalog capability changed')
    Draft202012Validator(info['input_schema']).validate(arguments)
    class Cancellation:
        def is_set(self):
            return cancelled()
    if cancelled():
        raise InterruptedError('Resource read cancelled')
    value = bridge.call_tool(name, arguments, cancel=Cancellation(), timeout_override=60, retry_on_disconnect=False)
    if cancelled():
        raise InterruptedError('Resource read cancelled')
    result = _call_mcp(
        'response_surfaces.mcp_validate_catalog_result',
        {'value': value, 'provider': provider, 'is_queue': queue is not None},
    )
    if queue is not None:
        from tofu_environments.capacity import queue_resources
        return {'provider': provider, 'queues': [{'name': queue, 'resources': queue_resources(result, queue)}]}
    return result
