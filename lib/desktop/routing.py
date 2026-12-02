"""Device placement for tool calls: the Home resolves each call to one device."""
from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)

DESKTOP_KIND = 'computer'


@dataclass(frozen=True)
class RoutingRefusal:
    code: str
    message: str
    agent: dict | None = None

    def __str__(self) -> str:
        return self.message


@dataclass(frozen=True)
class DeviceRoute:
    agent: dict
    reason: str


def device_kind(agent: dict) -> str:
    return _rust_call('desktop_routing_device_kind', {'agent': agent}, sanitize=True)


def _label(agent) -> str:
    return f"{agent.get('name') or agent['agent_id']} (agent {agent['agent_id']})"


def _owner_agents(user_id) -> list:
    from lib.desktop import bridge
    return bridge.list_agents(user_id=str(user_id or ''))


def route_device_call(
    user_id, *, kind: str = DESKTOP_KIND, selector=None
) -> DeviceRoute | RoutingRefusal:
    from lib.desktop import bridge, device_policy
    try:
        agents = _owner_agents(user_id)
    except Exception as error:
        logger.warning('[Routing] device registry unavailable: %s', error)
        return RoutingRefusal(
            'device_unavailable',
            f'The device registry is unavailable ({error}); nothing was sent.',
        )
    listing = bridge._devices_listing([a for a in agents if a['online']])
    sel_str = selector if isinstance(selector, str) and selector.strip() else None
    default_id = None
    policy_error = None
    if sel_str is None:
        try:
            default_id = device_policy.defaults(user_id).get(kind)
        except Exception as error:
            logger.warning('[Routing] default devices unavailable: %s', error)
            policy_error = str(error)
    outcome = _rust_call('desktop_routing_route_call', {
        'agents': agents,
        'kind': kind,
        'selector': sel_str,
        'listing': listing,
        'default_id': default_id,
        'policy_error': policy_error,
    }, sanitize=True)
    if outcome['routed']:
        return DeviceRoute(outcome['agent'], outcome['reason'])
    return RoutingRefusal(outcome['code'], outcome['message'], outcome['agent'])


def has_reachable_device(user_id) -> bool:
    try:
        return any(agent['online'] for agent in _owner_agents(user_id))
    except Exception as error:
        logger.debug('[Routing] device registry unavailable for exposure: %s', error)
        return False


def call_idempotency_key(task: dict, round_num, tool_call_id: str, fn_name: str) -> str:
    return _rust_call('desktop_routing_call_idempotency_key', {
        'user_id': str(task.get('_userId') or ''),
        'conv_id': str(task.get('convId') or ''),
        'task_id': str(task.get('id') or ''),
        'round_num': str(round_num),
        'tool_call_id': str(tool_call_id),
        'fn_name': str(fn_name),
    })


__all__ = ['DESKTOP_KIND', 'DeviceRoute', 'RoutingRefusal', 'call_idempotency_key',
           'device_kind', 'has_reachable_device', 'route_device_call']
