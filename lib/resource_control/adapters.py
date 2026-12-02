"""Lazy ports over execution/dispatch/storage owners; never a second ledger."""
from __future__ import annotations

import sys

from lib.server_boot._tail_bridge import call as _tail_call
from . import current_controller
from .contract import ResourcePort, ResourceSample


def _sample(values: dict) -> ResourceSample:
    return ResourceSample(**_tail_call('resource_control.normalize_sample', {'values': values}, sanitize=True, strict=False))


def bind_root(controller, runtime, admission) -> None:
    initial = runtime.agent_executor.resource_snapshot()['capacity']
    adm_cap = admission.resource_snapshot()['capacity']
    initial = min(initial, adm_cap or initial)

    def read():
        return ResourceSample(**_tail_call('resource_control.merge_root_sample', {
            'worker': runtime.agent_executor.resource_snapshot(), 'admitted': admission.resource_snapshot(),
        }, sanitize=True, strict=False))

    def resize(target):
        steps = _tail_call('resource_control.root_resize_plan', {
            'current_capacity': read().capacity, 'target': target, 'has_admission_capacity': bool(adm_cap),
        })
        for step in steps:
            admission.resize(target) if step == 'admission' else runtime.agent_executor.resize(target)

    controller.bind('execution.root', ResourcePort(
        read, resize, 1, max(initial, controller.launch_policy['root_maximum']), automatic=False,
    ), identity=runtime)


def bind_swarm(gate) -> None:
    controller = current_controller()
    if controller is None or not controller.launch_policy['automatic'] or controller.is_bound('execution.child', gate):
        return

    def make_port():
        initial = gate.capacity or controller.launch_policy['child_maximum']
        gate.resize(initial)
        read = lambda: ResourceSample(**_tail_call('resource_control.swarm_sample', {'snapshot': gate.snapshot()}, sanitize=True, strict=False))
        def acquire(owner, **kwargs):
            gate.acquire(owner_key=owner.owner_user_id, **kwargs)
            return lambda: gate.release(owner.owner_user_id)
        return ResourcePort(read, gate.resize, 1, max(initial, controller.launch_policy['child_maximum']), acquire=acquire, automatic=False)

    controller.bind_lazy('execution.child', gate, make_port)


def bind_dispatcher(dispatcher) -> None:
    controller = current_controller()
    if controller is None or controller.is_bound('model.requests', dispatcher):
        return
    p = controller.launch_policy
    controller.bind_lazy('model.requests', dispatcher, lambda: ResourcePort(
        lambda: _sample(dispatcher.resource_snapshot()), dispatcher.resize_resource_capacity,
        1, max(1, p['root_maximum'] + p['child_maximum']), automatic=False,
    ))


def bind_ephemeral() -> None:
    controller = current_controller()
    if controller is None or controller.is_bound('model.routes'):
        return
    from lib.llm_dispatch.ephemeral import count_ephemeral_slots
    controller.bind_lazy('model.routes', controller, lambda: ResourcePort(
        lambda: ResourceSample(max(1, count_ephemeral_slots()), used=count_ephemeral_slots()),
        lambda _target: None, 1, sys.maxsize, automatic=False,
    ))


def bind_storage(client) -> None:
    controller = current_controller()
    if controller is None:
        return
    auto = controller.launch_policy['automatic']
    if hasattr(client, 'resize_resource_capacity') and not controller.is_bound('storage.rpc', client):
        s = _sample(client.resource_snapshot())
        controller.bind('storage.rpc', ResourcePort(
            lambda: _sample(client.resource_snapshot()), client.resize_resource_capacity,
            1, max(s.capacity, s.ceiling or s.capacity), automatic=auto,
        ), identity=client)
    if hasattr(client, 'resource_frame_admission') and not controller.is_bound('storage.frames', client):
        frames = client.resource_frame_admission()
        read = lambda: ResourceSample(**_tail_call('resource_control.frames_sample', {'metrics': frames.metrics()}, sanitize=True, strict=False))
        cap = read().capacity
        controller.bind('storage.frames', ResourcePort(
            read, frames.resize, cap, max(cap, controller.launch_policy['frame_maximum']), automatic=auto,
        ), identity=client)
