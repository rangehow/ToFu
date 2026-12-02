"""Measured resource admission of portfolio starts (docs/ROUTER.md R10, portfolio; Rust cutover)."""
from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
import time

from lib.channels._rust_bridge import call as _rust
from lib.log import get_logger

logger = get_logger(__name__)


@dataclass(frozen=True)
class CapacityPorts:
    """Where the review reads capacity; specs replace them with recorded states."""

    model_route: Callable[[int, str], dict]
    queue_rows: Callable[[int, dict], list[dict]]
    now_ms: Callable[[], int]


def project_router_model(owner: int, project: str) -> str:
    """The model a forward to ``project``'s Project Router would run on."""
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.scheduler.conversation_dispatch import scheduled_turn_model
    binding = ProjectCoordinationRepository(owner).read(project)
    return scheduled_turn_model(binding['conversationId'] if binding['availability'] == 'available' else None,
                                user_id=owner)


def _model_route(owner: int, project: str) -> dict:
    from lib.llm_dispatch import get_dispatcher
    model = project_router_model(owner, project)
    return {'model': model, **get_dispatcher().route_admission(model)}


def _queue_rows(owner: int, gpu_queue: dict) -> list[dict]:
    from lib.response_surfaces.mcp import read_catalog
    catalog = read_catalog(gpu_queue['connection'], 'queue', user_id=owner, cancelled=lambda: False,
                           queue=gpu_queue['queue'])
    return catalog['queues'][0]['resources']


def production_ports() -> CapacityPorts:
    return CapacityPorts(model_route=_model_route, queue_rows=_queue_rows,
                         now_ms=lambda: int(time.time() * 1000))


def _provider_deferral(route: dict, now: int) -> dict | None:
    return _rust('router.portfolio.provider_deferral', {'route': route, 'now_ms': now})['deferral']


def _gpu_deferral(owner: int, opportunity: dict, ports: CapacityPorts, now: int) -> dict | None:
    validation = opportunity['validation']
    if validation['cost']['gpuHours'] <= 0:
        return None
    queue = validation['gpuQueue']
    try:
        rows = ports.queue_rows(owner, queue)
    except Exception as error:
        logger.info('[Portfolio] GPU queue %s via %s unreadable; the start waits: %s',
                    queue['queue'], queue['connection'], error)
        return _rust('router.portfolio.gpu_deferral', {
            'opportunity': opportunity, 'error': f'{type(error).__name__}: {error}', 'now_ms': now,
        })['deferral']
    return _rust('router.portfolio.gpu_deferral', {
        'opportunity': opportunity, 'rows': list(rows), 'now_ms': now,
    })['deferral']


def resource_deferral(owner: int, opportunity: dict, *, ports: CapacityPorts | None = None) -> tuple[dict | None, dict]:
    """Return (deferral or None, measured resources) for one start."""
    ports = ports or production_ports()
    now = ports.now_ms()
    route = ports.model_route(owner, opportunity['projectPath'])
    deferral = _provider_deferral(route, now)
    if deferral is not None:
        return deferral, {}
    deferral = _gpu_deferral(owner, opportunity, ports, now)
    if deferral is not None:
        return deferral, {}
    measured = {'model': route['model'], 'observedAt': now}
    if opportunity['validation']['gpuQueue'] is not None:
        measured['gpuQueue'] = opportunity['validation']['gpuQueue']['queue']
    return None, measured


__all__ = ['CapacityPorts', 'production_ports', 'project_router_model', 'resource_deferral']
