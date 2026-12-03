"""Serving-loop feedback lifecycle over one fixed, hardware-independent policy."""
from __future__ import annotations

import asyncio
import threading

from lib.server_boot._tail_bridge import call as _tail_call
from runtime_guards import MAX_TASK_CONCURRENCY, resolve_deployment_mode
from . import ResourceController, install_controller
from .adapters import bind_root
from .contract import catalog_document

FRAME_MAXIMUM_BYTES = 1 << 32


def launch_policy(environ) -> dict:
    return _tail_call('resource_control.launch_policy_doc', {
        'deployment_mode': resolve_deployment_mode(environ),
        'max_task_concurrency': MAX_TASK_CONCURRENCY, 'frame_maximum_bytes': FRAME_MAXIMUM_BYTES,
    })


def start_controller(runtime):
    from lib.agent_core.admission import controller as admission
    controller = ResourceController()
    controller.launch_policy = launch_policy(runtime.environ)
    bind_root(controller, runtime, admission)
    install_controller(controller)
    return controller


def _feedback_sample(runtime, cancelled):
    controller = runtime.resource_controller
    before = controller.snapshot()
    if cancelled.is_set() or runtime.shutdown_requested.is_set():
        return before, before
    return before, controller.tick()


async def run_controller(runtime) -> None:
    interval, cancelled = catalog_document()['control']['sample_seconds'], threading.Event()
    try:
        while not runtime.shutdown_requested.is_set():
            await asyncio.sleep(interval)
            try:
                if runtime.shutdown_requested.is_set():
                    break
                before, after = await asyncio.to_thread(_feedback_sample, runtime, cancelled)
                if after['revision'] != before['revision']:
                    changes = _tail_call('resource_control.diff_snapshot_changes', {'before': before, 'after': after}, sanitize=True, strict=False)
                    runtime.logger.info('[Resources] revision=%d changes=%s', after['revision'], changes)
            except Exception as exc:
                runtime.logger.warning('[Resources] adjustment deferred (%s)', type(exc).__name__)
    finally:
        cancelled.set()
