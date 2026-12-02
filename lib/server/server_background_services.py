"""Lifecycle-owned background services and crash-resume sweeps."""

from __future__ import annotations

import importlib
import logging
import os
import sys
import threading
import time
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass, field
from typing import Any

from lib.runtime._rust_bridge import call as _rust_call

_LAN_DISCOVERY_LOCK = threading.Lock()
_LAN_DISCOVERY_RESPONDER: Any | None = None
STOPPING_OWNER_KEY = 'tofu_background_service_stopping'
LATE_OWNERS_KEY = 'tofu_background_services_late'


def start_lan_discovery_responder(
    port: int, *, bind_host: str, environ: Mapping[str, str],
) -> Any | None:
    """Start or reuse the one LAN responder owned by this request process."""
    global _LAN_DISCOVERY_RESPONDER
    from lib.desktop.pairing import maybe_start_responder
    with _LAN_DISCOVERY_LOCK:
        current = _LAN_DISCOVERY_RESPONDER
        if current is not None and current.is_running():
            return current
        responder = maybe_start_responder(port, environ=environ, bind_host=bind_host)
        if responder is not None:
            _LAN_DISCOVERY_RESPONDER = responder
        return responder


def stop_lan_discovery_responder(timeout: float = 2.0) -> bool:
    """Stop the exact process-owned LAN responder without duplicating it."""
    global _LAN_DISCOVERY_RESPONDER
    with _LAN_DISCOVERY_LOCK:
        responder = _LAN_DISCOVERY_RESPONDER
    if responder is None:
        return True
    stopped = responder.stop(timeout=timeout)
    if stopped:
        with _LAN_DISCOVERY_LOCK:
            if _LAN_DISCOVERY_RESPONDER is responder:
                _LAN_DISCOVERY_RESPONDER = None
    return stopped


def _timed(log: logging.Logger, label: str, fn: Callable[[], Any]) -> Any:
    started = time.monotonic()
    try:
        return fn()
    finally:
        log.info('[Server] background-services step %s took %.1fs', label, time.monotonic() - started)


def start_background_services(
    app: Any, *, process_role: str = 'all',
    load_saved_proxy_config: Callable[[], Any],
    bootstrap_personal_key: Callable[[], Any],
    logger: logging.Logger | None = None,
    environ: Mapping[str, str] | None = None,
) -> None:
    """Start the readiness-critical lifecycle-owned workers."""
    from lib.tools.environment_capabilities import record_environment_launch_facts
    from runtime_guards import distributed_preview_is_read_only

    log = logger or logging.getLogger('server')
    env = os.environ if environ is None else environ
    caps = _rust_call('server.background_services.plan_role_capabilities', {'process_role': process_role})
    process_role = caps['role']
    record_environment_launch_facts(app)

    if distributed_preview_is_read_only(env):
        log.info('[Server] background services disabled by distributed read-only preview fence (role=%s)',
                 process_role)
        return

    try:
        _timed(log, 'process-services', lambda: start_registered_background_services(
            app, process_role=process_role))
    except Exception as exc:
        log.warning('[Server] process background services failed: %s', exc)

    if caps['network_configuration']:
        load_saved_proxy_config()
    if caps['request_services']:
        bootstrap_personal_key()
        from lib.tasks_pkg.command_control_runtime import configure
        configure(app, process_role=process_role, environ=env)
        from lib.conversation_sync.delivery_runtime import ensure_started
        _timed(log, 'conversation-delivery', lambda: ensure_started(app))

    if caps['attempt_execution']:
        from lib.durable_worker.runtime import ensure_workers_started
        if _timed(log, 'durable-workers', lambda: ensure_workers_started(app, environ=env)):
            log.info('[Server] canonical conversation and automation workers armed')

    if caps['task_workers']:
        try:
            from lib.integration_control import ensure_worker_started
            if ensure_worker_started():
                log.info('[Server] deterministic integration worker armed')
        except Exception as exc:
            log.warning('[Server] integration worker start failed: %s', exc)
        try:
            from lib.project_mod import task_spares
            task_spares.warm()
        except Exception as exc:
            log.warning('[Server] task spare warm-up failed to start: %s', exc)


def start_deferred_background_services(
    app: Any, *, process_role: str = 'all',
    logger: logging.Logger | None = None,
    environ: Mapping[str, str] | None = None,
) -> None:
    """Run best-effort sweeps/probes after the readiness gate opens."""
    from runtime_guards import distributed_preview_is_read_only

    log = logger or logging.getLogger('server')
    env = os.environ if environ is None else environ
    caps = _rust_call('server.background_services.plan_role_capabilities', {'process_role': process_role})
    process_role = caps['role']

    if distributed_preview_is_read_only(env):
        log.info('[Server] deferred background services disabled by distributed read-only preview fence (role=%s)',
                 process_role)
        return

    try:
        from lib.tools.environment_capabilities import environment_snapshot
        _timed(log, 'environment-snapshot', environment_snapshot)
    except Exception as exc:
        log.warning('[Server] environment-capability probe failed: %s', exc)

    if caps['task_workers']:
        try:
            from lib.motion_video.engine import resume_interrupted_jobs
            resumed = _timed(log, 'motion-resume', resume_interrupted_jobs)
            if resumed:
                log.info('[Server] resumed %d interrupted motion job(s)', resumed)
        except Exception as exc:
            log.warning('[Server] motion job resume failed: %s', exc)

        try:
            from lib.research.api import resume_interrupted_research
            resumed = _timed(log, 'research-resume', resume_interrupted_research)
            if resumed:
                log.info('[Server] resumed %d interrupted research job(s)', resumed)
        except Exception as exc:
            log.warning('[Server] research job resume failed: %s', exc)

        try:
            from lib.research.action_startup import resume_interrupted_actions
            resumed = _timed(log, 'research-action-resume', lambda: resume_interrupted_actions(
                stop_event=app.extensions.get('tofu_shutdown_requested')))
            if resumed:
                log.info('[Server] resumed %d interrupted Research action(s)', resumed)
        except Exception as exc:
            log.warning('[Server] Research action startup resume failed: %s', exc)

        try:
            from lib.slides.api import resume_interrupted_decks
            resumed = _timed(log, 'slides-resume', resume_interrupted_decks)
            if resumed:
                log.info('[Server] resumed %d interrupted slides job(s)', resumed)
        except Exception as exc:
            log.warning('[Server] slides job resume failed: %s', exc)

        try:
            from lib.paper.podcast_engine.worker import mark_interrupted_podcasts
            _timed(log, 'podcast-sweep', mark_interrupted_podcasts)
        except Exception as exc:
            log.warning('[Server] podcast interrupted sweep failed: %s', exc)

    if caps['request_services']:
        try:
            lan_args = _rust_call('server.background_services.plan_lan_discovery_args', {
                'raw_port': env.get('_TOFU_RUNTIME_PORT'),
                'raw_host': env.get('_TOFU_RUNTIME_HOST'),
            })
            responder = start_lan_discovery_responder(
                lan_args['port'], environ=env, bind_host=lan_args['bind_host'])
            if responder is not None:
                log.info('[Server] LAN discovery responder up on UDP 15001 (%s)', responder.url)
        except Exception as exc:
            log.warning('[Server] LAN discovery responder failed: %s', exc)


def start_registered_background_services(app, *, process_role='all'):
    """Start role-scoped schedulers/plugin workers once for a serving app."""
    log = logging.getLogger(__name__)
    caps = _rust_call('server.background_services.plan_role_capabilities', {'process_role': process_role})
    process_role = caps['role']
    extensions = getattr(app, 'extensions', None)
    if extensions is None:
        extensions = {}
        app.extensions = extensions
    marker = 'tofu_registered_background_services'
    if extensions.get(marker):
        _rust_call('server.background_services.validate_role_latch', {
            'registered_role': extensions.get('tofu_registered_background_services_role', 'all'),
            'requested_role': process_role,
        })
        return 0
    extensions[marker] = True
    extensions['tofu_registered_background_services_role'] = process_role
    started = 0

    for spec in _rust_call('server.background_services.bridge_relay_specs', {}):
        try:
            fn = getattr(importlib.import_module(spec['module']), spec['start_fn'])
            if fn(process_role=process_role, environ=os.environ) == 'owner':
                started += 1
        except Exception as exc:
            log.warning('%s %s: %s', spec['warn_start'], process_role, exc)

    if caps['scheduled_jobs']:
        try:
            from lib.channels.adapters import installed_channel_adapters
            from lib.channels.bots.supervisor import start_bot_sessions
            from lib.channels.github.supervisor import start_github_sessions
            from lib.identity import PERSONAL_USER_ID, PrincipalContext
            from lib.scheduler.manager import start_scheduler_worker
            from runtime_guards import load_deployment_configuration

            deployment = load_deployment_configuration()
            scheduler_principal = PrincipalContext.system(
                subject_id='scheduler-worker',
                owner_user_id=PERSONAL_USER_ID if deployment.mode == 'personal' else None,
                scopes={'scheduler:run'},
            )
            for adapter in installed_channel_adapters().values():
                adapter.supervisor.start_channel_bridges()
            start_github_sessions()
            start_bot_sessions()
            start_scheduler_worker(principal=scheduler_principal)
            started += 1
        except Exception as exc:
            log.warning('Scheduler worker start deferred (DB unavailable): %s', exc)

        try:
            from lib.database_panel.maintenance import start_maintenance
            if start_maintenance():
                started += 1
        except Exception as exc:
            log.warning('Database panel maintenance start failed: %s', exc)

    if caps['request_services']:
        def start_feed():
            from runtime_guards import load_deployment_configuration
            if load_deployment_configuration().mode != 'personal':
                return False
            from lib.oauth.codex_catalog import start_codex_catalog_refresher
            return start_codex_catalog_refresher(discover_shared_login=True)

        try:
            if not _schedule_post_ready(
                    app, start_feed, name='tofu-post-ready-codex-feed', require_execution=True):
                if 'tofu_boot_runner' not in extensions:
                    started += int(start_feed())
        except Exception as exc:
            log.warning('Codex model catalogue refresher start deferred: %s', exc)

    if caps['task_workers']:
        try:
            from lib.identity import PrincipalContext
            from lib.knowledge.enrichment import resume_visual_enrichment
            knowledge_principal = PrincipalContext.system(
                subject_id='knowledge-enrichment-worker', scopes={'knowledge:maintain'})
            started += int(resume_visual_enrichment(principal=knowledge_principal) or 0)
        except Exception as exc:
            log.warning('Knowledge visual enrichment start deferred: %s', exc)

    started += _run_or_schedule_plugin_startup_hooks(app, process_role=process_role)
    return started


def _run_or_schedule_plugin_startup_hooks(app, *, process_role: str) -> int:
    """Run ``tofu.startup`` plugin hooks; post-gate when a gate exists."""
    log = logging.getLogger(__name__)
    caps = _rust_call('server.background_services.plan_role_capabilities', {'process_role': process_role})
    if not caps['task_workers']:
        return 0
    from lib.app.plugin_registry import run_startup_hooks
    if _schedule_post_ready(
            app, lambda: run_startup_hooks(app), name='tofu-post-ready-plugin-startup-hooks'):
        return 0
    try:
        return int(run_startup_hooks(app) or 0)
    except Exception as exc:
        log.warning('Plugin startup hooks deferred: %s', exc)
        return 0


def _schedule_post_ready(app, callback: Callable[[], Any], *, name: str,
                         require_execution: bool = False) -> bool:
    """Schedule on the serving owner; callers retain explicit inline behavior."""
    import asyncio
    extensions = getattr(app, 'extensions', None) or {}
    gate = extensions.get('tofu_production_startup_gate')
    stop_event = extensions.get('tofu_shutdown_requested')
    runtime = (extensions.get('tofu_serving_loop_lifecycle') or {}).get('runtime')
    if gate is None or runtime is None:
        return False

    async def run() -> None:
        await gate.wait()
        if stop_event is not None and stop_event.is_set():
            return

        def run_if_ready() -> bool:
            if stop_event is not None and stop_event.is_set():
                return True
            if require_execution:
                from lib.server.server_boot_readiness import application_boot_snapshot
                if application_boot_snapshot(app)['status'] != 'ready':
                    return False
            if stop_event is None or not stop_event.is_set():
                callback()
            return True

        try:
            from lib.server.server_boot_readiness import BOOT_RETRY_AFTER_SECONDS
            while not await asyncio.to_thread(run_if_ready):
                await asyncio.sleep(BOOT_RETRY_AFTER_SECONDS)
        except Exception as exc:
            logging.getLogger(__name__).warning('%s failed: %s', name, exc)

    runtime.create_task(run(), name=name)
    return True


@dataclass(frozen=True)
class LateBackgroundOwner:
    """A process background owner still live after its bounded stop."""
    label: str
    writes_storage: bool
    reason: str = field(default='', compare=False)

    def describe(self) -> str:
        return _rust_call('server.background_services.describe_late_owner', {
            'label': self.label, 'reason': self.reason,
        })


class BackgroundOwnersStillLive(RuntimeError):
    """Background owners outlived their stop (docs/modules/infra_runtime.md)."""

    def __init__(self, owners: Iterable[LateBackgroundOwner], *, detail: str = ''):
        self.owners = tuple(owners)
        res = _rust_call('server.background_services.format_still_live_error', {
            'owners': [
                {'label': o.label, 'writes_storage': o.writes_storage, 'reason': o.reason}
                for o in self.owners
            ],
            'detail': detail,
        })
        self.fences_storage = res['fences_storage']
        super().__init__(res['message'])


def _process_background_owners() -> tuple:
    """``(label, module, stop, capability, writes_storage, begin_stopping)`` in stop order."""
    from lib.channels.adapters import installed_channel_adapters
    adapters = [
        {'channel': a.channel, 'supervisor_module': a.supervisor_module}
        for a in installed_channel_adapters().values()
    ]
    rows = _rust_call('server.background_services.plan_process_owners', {'channel_adapters': adapters})
    return tuple(tuple(row) for row in rows)


def _exc_reason(exc: Exception) -> str:
    return _rust_call('server.background_services.truncate_reason', {
        'exc_type': type(exc).__name__, 'exc_msg': str(exc),
    })


def begin_stopping_registered_background_services(app) -> int:
    """Ask owners that take no part in the drain to begin stopping; joins nothing."""
    extensions = getattr(app, 'extensions', {})
    if not extensions.get('tofu_registered_background_services'):
        return 0
    caps = _rust_call('server.background_services.plan_role_capabilities', {
        'process_role': extensions.get('tofu_registered_background_services_role', 'all'),
    })
    asked = 0
    for label, module_name, _stop, capability, _writes, begin_name in _process_background_owners():
        if begin_name is None or module_name not in sys.modules or not caps.get(capability):
            continue
        try:
            getattr(importlib.import_module(module_name), begin_name)()
            asked += 1
        except Exception as exc:
            logging.getLogger(__name__).warning('%s stop request failed: %s', label, exc)
    return asked


def stop_registered_background_services(app, *, timeout: float = 2.0) -> int:
    """Stop process/plugin-owned workers with bounded, idempotent joins."""
    log = logging.getLogger(__name__)
    extensions = getattr(app, 'extensions', {})
    marker = 'tofu_registered_background_services'
    if not extensions.get(marker):
        return 0
    caps = _rust_call('server.background_services.plan_role_capabilities', {
        'process_role': extensions.get('tofu_registered_background_services_role', 'all'),
    })
    stopped = 0
    late: list[LateBackgroundOwner] = []

    if caps['task_workers']:
        try:
            extensions[STOPPING_OWNER_KEY] = 'plugin shutdown hooks'
            from lib.app.plugin_registry import run_shutdown_hooks
            stopped += int(run_shutdown_hooks(app) or 0)
        except Exception as exc:
            late.append(LateBackgroundOwner('plugin shutdown hooks', writes_storage=True, reason=_exc_reason(exc)))
            log.warning('Plugin shutdown hooks failed: %s', exc)

    for spec in _rust_call('server.background_services.bridge_relay_specs', {}):
        label = spec['label']
        try:
            extensions[STOPPING_OWNER_KEY] = label
            stop_fn = getattr(importlib.import_module(spec['module']), spec['stop_fn'])
            if not stop_fn(timeout=timeout):
                late.append(LateBackgroundOwner(label, writes_storage=False, reason='still running'))
                log.warning('%s did not stop within %.1fs', label, timeout)
        except Exception as exc:
            late.append(LateBackgroundOwner(label, writes_storage=False, reason=_exc_reason(exc)))
            log.warning('%s shutdown failed: %s', label, exc)

    for label, module_name, stop_name, capability, writes_storage, _begin in _process_background_owners():
        if not caps.get(capability):
            continue
        try:
            extensions[STOPPING_OWNER_KEY] = label
            stop_fn = getattr(importlib.import_module(module_name), stop_name)
            if stop_fn(timeout=timeout):
                stopped += 1
            else:
                late.append(LateBackgroundOwner(label, writes_storage=writes_storage, reason='still running'))
                log.warning('%s did not stop within %.1fs', label, timeout)
        except Exception as exc:
            late.append(LateBackgroundOwner(label, writes_storage=writes_storage, reason=_exc_reason(exc)))
            log.warning('%s shutdown failed: %s', label, exc)

    extensions.pop(STOPPING_OWNER_KEY, None)
    extensions[LATE_OWNERS_KEY] = tuple(late)
    extensions[marker] = bool(late)
    if not late:
        extensions.pop('tofu_registered_background_services_role', None)
    return stopped


__all__ = [
    'BackgroundOwnersStillLive', 'LATE_OWNERS_KEY', 'LateBackgroundOwner',
    'begin_stopping_registered_background_services', 'start_registered_background_services',
    'stop_registered_background_services', 'start_background_services',
    'start_deferred_background_services', 'start_lan_discovery_responder',
    'stop_lan_discovery_responder',
]
