"""Ownership boundary for resources attached to Hypercorn's serving loop."""

from __future__ import annotations

import asyncio
import logging
import os
from collections.abc import Mapping
from typing import Any, Coroutine

from lib.agent_core.worker_executor import RecoverableAgentExecutor
from lib.observability import InstrumentedThreadPoolExecutor
from lib.runtime._rust_bridge import call as _rust_call
from runtime_guards import deployment_resource_default


def _worker_count(key: str, environ: Mapping[str, str], logger: logging.Logger) -> int:
    """Resolve an idle-reuse target without letting malformed env block boot."""
    res = _rust_call('server.loop_runtime.resolve_worker_count', {
        'key': key,
        'raw': str(environ.get(key, '') or ''),
        'deployment_default': int(deployment_resource_default(key, environ)),
    })
    if res['debug_log']:
        logger.debug('%s', res['debug_log'])
    return res['value']


def _cleanup_interval(environ: Mapping[str, str], logger: logging.Logger) -> int:
    res = _rust_call('server.loop_runtime.resolve_cleanup_interval', {
        'raw': str(environ.get('TOFU_TASK_CLEANUP_INTERVAL', '') or ''),
    })
    if res['debug_log']:
        logger.debug('%s', res['debug_log'])
    return res['value']


def _agent_stuck_replacements(workers: int, environ: Mapping[str, str], logger: logging.Logger) -> int:
    """Bound physical threads retained while proven-wedged calls unwind."""
    res = _rust_call('server.loop_runtime.resolve_agent_stuck_replacements', {
        'workers': int(workers),
        'raw': str(environ.get('TOFU_AGENT_STUCK_REPLACEMENTS', '') or ''),
    })
    if res['debug_log']:
        logger.debug('%s', res['debug_log'])
    return res['value']


def _executor_idle_seconds(environ: Mapping[str, str], logger: logging.Logger) -> int:
    """Resolve the executor retirement window; explicit zero disables it."""
    res = _rust_call('server.loop_runtime.resolve_executor_idle_seconds', {
        'raw': str(environ.get('TOFU_EXECUTOR_IDLE_SECONDS', '') or ''),
        'deployment_default': int(deployment_resource_default('TOFU_EXECUTOR_IDLE_SECONDS', environ)),
    })
    if res['debug_log']:
        logger.debug('%s', res['debug_log'])
    return res['value']


class ServingLoopRuntime:
    """Own executors and periodic jobs installed on one serving loop."""

    def __init__(
        self, loop: asyncio.AbstractEventLoop, shutdown_requested: Any,
        *, environ: Mapping[str, str] | None = None,
        logger: logging.Logger | None = None,
    ) -> None:
        self.loop = loop
        self.shutdown_requested = shutdown_requested
        self.environ = os.environ if environ is None else environ
        self.logger = logger or logging.getLogger(__name__)
        self.sync_executor: InstrumentedThreadPoolExecutor | None = None
        self.agent_executor: RecoverableAgentExecutor | None = None
        self.resource_controller = None
        self.resource_task: asyncio.Task[None] | None = None
        self.reaper_task: asyncio.Task[None] | None = None
        self.executor_reaper_task: asyncio.Task[None] | None = None
        self._tasks: set[asyncio.Task[Any]] = set()
        self._started = False
        self._stopped = False

    def start(self) -> 'ServingLoopRuntime':
        """Attach owned demand executors, task spawning and maintenance to the loop."""
        if self._started:
            return self
        if self._stopped:
            raise RuntimeError('serving-loop runtime cannot restart after stop')

        default_installed = False
        try:
            sync_workers = _worker_count('TOFU_SYNC_WORKERS', self.environ, self.logger)
            self.sync_executor = InstrumentedThreadPoolExecutor(
                max_workers=sync_workers, thread_name_prefix='tofu-sync',
                metric_pool='sync', idle_retain_threads=min(2, sync_workers),
            )
            self.loop.set_default_executor(self.sync_executor)
            default_installed = True
            self.logger.info('[Server] Sync route executor idle reuse target: %d threads', sync_workers)

            agent_workers = _worker_count('TOFU_AGENT_WORKERS', self.environ, self.logger)
            agent_stuck_replacements = _agent_stuck_replacements(agent_workers, self.environ, self.logger)
            self.agent_executor = RecoverableAgentExecutor(
                max_workers=agent_workers, queue_capacity=0,
                max_abandoned_workers=agent_stuck_replacements,
                thread_name_prefix='tofu-agent', metric_pool='agent', idle_retain_threads=0,
            )
            from lib.tasks_pkg.spawn import set_agent_executor, set_serving_loop
            set_agent_executor(self.agent_executor)
            set_serving_loop(self.loop)
            self.logger.info('[Server] Demand-driven agent executor idle_reuse=%d stuck_replacements=%d',
                             agent_workers, agent_stuck_replacements)

            from lib.agent_core.push import hub as push_hub
            push_hub.set_loop(self.loop)

            interval = _cleanup_interval(self.environ, self.logger)
            if interval > 0:
                self.reaper_task = self.loop.create_task(
                    self._task_reaper(interval), name='tofu-finished-task-reaper')
                self.logger.info('[Server] Finished-task reaper every %ds', interval)

            executor_idle_seconds = _executor_idle_seconds(self.environ, self.logger)
            if executor_idle_seconds > 0:
                sweep_interval = min(60, executor_idle_seconds)
                self.executor_reaper_task = self.loop.create_task(
                    self._executor_reaper(sweep_interval, executor_idle_seconds),
                    name='tofu-idle-executor-reaper',
                )
                self.logger.info('[Server] Idle executor retirement after %ds (sweep=%ds)',
                                 executor_idle_seconds, sweep_interval)
            from lib.resource_control.runtime import start_controller, run_controller
            self.resource_controller = start_controller(self)
            self.resource_task = self.loop.create_task(
                run_controller(self), name='tofu-resource-controller')
        except BaseException:
            self._detach_resource_controller()
            try:
                from lib.tasks_pkg.spawn import set_agent_executor, set_serving_loop
                set_serving_loop(None)
                set_agent_executor(None)
            except Exception as exc:
                self.logger.debug('[Server] task runtime rollback detach failed: %s', exc)
            try:
                from lib.agent_core.push import hub as push_hub
                push_hub.clear_loop(self.loop)
            except Exception as exc:
                self.logger.debug('[Server] push-loop rollback detach failed: %s', exc)
            for attr in ('reaper_task', 'executor_reaper_task'):
                task = getattr(self, attr)
                if task is not None:
                    task.cancel()
                    setattr(self, attr, None)
            if self.agent_executor is not None:
                self.agent_executor.shutdown(wait=False, cancel_futures=True)
                self.agent_executor = None
            if not default_installed and self.sync_executor is not None:
                self.sync_executor.shutdown(wait=False, cancel_futures=True)
                self.sync_executor = None
            raise

        self._started = True
        return self

    def create_task(self, awaitable: Coroutine[Any, Any, Any], *, name: str) -> asyncio.Task[Any]:
        """Create and strongly own one serving-loop background task."""
        if not self._started or self._stopped:
            awaitable.close()
            raise RuntimeError('serving-loop runtime is not accepting tasks')
        task = self.loop.create_task(awaitable, name=name)
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)
        return task

    async def _task_reaper(self, interval: int) -> None:
        from lib.agent_core.task_runtime import cleanup_stale_task_runtimes
        from lib.tasks_pkg.manager import cleanup_old_tasks
        while not self.shutdown_requested.is_set():
            await asyncio.sleep(interval)
            if self.shutdown_requested.is_set():
                break
            try:
                await asyncio.to_thread(cleanup_old_tasks)
                await asyncio.to_thread(cleanup_stale_task_runtimes)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                self.logger.warning('[Server] task reaper sweep failed: %s', exc)

    async def _executor_reaper(self, sweep_interval: int, idle_seconds: int) -> None:
        while not self.shutdown_requested.is_set():
            await asyncio.sleep(sweep_interval)
            if self.shutdown_requested.is_set():
                break
            try:
                self._retire_idle_executors(idle_seconds)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                self.logger.warning('[Server] idle executor retirement failed: %s', exc, exc_info=True)

    def _retire_idle_executors(self, idle_seconds: int) -> dict[str, int]:
        """Publish lazy replacement pools, then drain idle old generations."""
        retired: dict[str, int] = {}

        old_sync = self.sync_executor
        if old_sync is not None:
            sync_state = old_sync.idle_retirement_snapshot(idle_seconds)
            if sync_state['due']:
                replacement_sync = InstrumentedThreadPoolExecutor(
                    max_workers=old_sync._max_workers, thread_name_prefix='tofu-sync',
                    metric_pool='sync', idle_retain_threads=min(2, old_sync._max_workers),
                )
                try:
                    self.loop.set_default_executor(replacement_sync)
                except BaseException:
                    replacement_sync.shutdown(wait=False, cancel_futures=True)
                    raise
                self.sync_executor = replacement_sync
                sync_threads = int(sync_state['resident_threads'])
                old_sync.record_idle_retirement(sync_threads)
                old_sync.shutdown(wait=False, cancel_futures=False)
                retired['sync'] = sync_threads

        old_agent = self.agent_executor
        if old_agent is not None:
            agent_state = old_agent.idle_retirement_snapshot(idle_seconds)
            if agent_state['due']:
                replacement_agent = RecoverableAgentExecutor(
                    max_workers=old_agent._max_workers,
                    queue_capacity=old_agent.queue_capacity,
                    max_abandoned_workers=old_agent.max_abandoned_workers,
                    thread_name_prefix='tofu-agent', metric_pool='agent', idle_retain_threads=0,
                )
                from lib.tasks_pkg.spawn import set_agent_executor
                try:
                    set_agent_executor(replacement_agent)
                except BaseException:
                    replacement_agent.shutdown(wait=False, cancel_futures=True)
                    raise
                self.agent_executor = replacement_agent
                agent_threads = int(agent_state['resident_threads'])
                old_agent.record_idle_retirement(agent_threads)
                old_agent.shutdown(wait=False, cancel_futures=False)
                retired['agent'] = agent_threads

        if retired:
            self.logger.info('[Server] Retired idle executor workers: %s (capacity preserved lazily)', retired)
        return retired

    def _detach_resource_controller(self):
        if self.resource_task is not None:
            self.resource_task.cancel()
        if self.resource_controller is not None:
            from lib.resource_control import uninstall_controller
            uninstall_controller(self.resource_controller)
            self.resource_controller = None

    async def _stop_task(self, task: asyncio.Task[Any] | None, label: str) -> None:
        if task is None or task.done():
            return
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
        except Exception as exc:
            self.logger.warning('[Server] %s stop failed: %s', label, exc)

    async def stop(self) -> None:
        """Cancel owned jobs and reject new work on the dedicated agent pool."""
        if self._stopped:
            return
        self._stopped = True
        resource_task = self.resource_task
        self._detach_resource_controller()
        self.resource_task = None
        if resource_task is not None:
            try:
                await resource_task
            except asyncio.CancelledError:
                pass

        for attr, label in (('reaper_task', 'task reaper'), ('executor_reaper_task', 'executor reaper')):
            task = getattr(self, attr)
            setattr(self, attr, None)
            await self._stop_task(task, label)

        owned = tuple(self._tasks)
        self._tasks.clear()
        for background in owned:
            if not background.done():
                background.cancel()
        if owned:
            for result in await asyncio.gather(*owned, return_exceptions=True):
                if isinstance(result, BaseException) and not isinstance(result, asyncio.CancelledError):
                    self.logger.warning('[Server] serving-loop background stop failed: %s', result)

        from lib.tasks_pkg.spawn import set_agent_executor, set_serving_loop
        set_serving_loop(None)
        set_agent_executor(None)

        from lib.agent_core.push import hub as push_hub
        clear_loop = getattr(push_hub, 'clear_loop', None)
        if callable(clear_loop):
            clear_loop(self.loop)

        executor = self.agent_executor
        self.agent_executor = None
        if executor is not None:
            executor.shutdown(wait=False, cancel_futures=True)

        self._retire_sync_executor()

    def _retire_sync_executor(self) -> None:
        """Hand loop teardown a fresh default executor; abandon orphaned jobs."""
        retired = self.sync_executor
        if retired is None:
            return
        replacement = InstrumentedThreadPoolExecutor(
            max_workers=retired._max_workers, thread_name_prefix='tofu-sync', metric_pool='sync',
        )
        try:
            self.loop.set_default_executor(replacement)
        except BaseException:
            replacement.shutdown(wait=False, cancel_futures=True)
            raise
        self.sync_executor = None
        retired.shutdown(wait=False, cancel_futures=True)


__all__ = ['ServingLoopRuntime', '_agent_stuck_replacements', '_executor_idle_seconds']
