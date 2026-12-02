"""Bounded production cleanup run from Quart's native shutdown lifespan."""

from __future__ import annotations

import asyncio
import concurrent.futures
import importlib
import logging
import os
import signal
import sys
import threading
import time
from typing import Any

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

_MODULE_LOG = get_logger(__name__)
PROCESS_BACKGROUND_STOP_SECONDS = 10.0


def _shutdown_loaded_module(module_name: str, close_name: str, **kwargs: Any) -> None:
    """Join an optional owner's in-flight import on the shutdown worker."""
    if module_name not in sys.modules:
        return
    module = importlib.import_module(module_name)
    getattr(module, close_name)(**kwargs)


def _call_within_wall_deadline(deadline_seconds: float, function, *args, **kwargs):
    """Run ``function`` on its own thread and wait for it on this thread's clock."""
    outcome = concurrent.futures.Future()

    def run():
        try:
            outcome.set_result(function(*args, **kwargs))
        except BaseException as exc:
            outcome.set_exception(exc)

    threading.Thread(
        target=run, name=f"tofu-shutdown-{getattr(function, '__name__', 'call')}",
        daemon=True).start()
    return outcome.result(timeout=deadline_seconds)


async def _stop_independent_producers(log: logging.Logger) -> None:
    """Join independent producer loops together, before retiring consumers."""
    owners = _rust_call('server.shutdown.independent_producers', {})

    async def stop(spec):
        try:
            options = {} if spec['timeout'] is None else {'timeout': spec['timeout']}
            await asyncio.to_thread(_shutdown_loaded_module, spec['module'], spec['function'], **options)
        except Exception as exc:
            log.warning('[Server] %s stop failed: %s', spec['label'], exc)

    joining = asyncio.gather(*(stop(spec) for spec in owners), return_exceptions=True)
    interrupted = False
    while not joining.done():
        try:
            await asyncio.shield(joining)
        except asyncio.CancelledError:
            interrupted = True
    outcomes = joining.result()
    if interrupted:
        raise asyncio.CancelledError
    for outcome in outcomes:
        if isinstance(outcome, BaseException):
            raise outcome


def graceful_shutdown_signals() -> list[int]:
    """Return the platform signals routed through the graceful-drain path."""
    return [
        registered_signal
        for name in ('SIGTERM', 'SIGINT', 'SIGHUP')
        if (registered_signal := getattr(signal, name, None)) is not None
    ]


def shutdown_hard_deadline_seconds() -> float:
    """Return the bounded wall-time budget for signal-driven shutdown."""
    raw = os.environ.get('TOFU_SHUTDOWN_HARD_SECS', '') or '30'
    res = _rust_call('server.shutdown.clamp_budget', {'kind': 'hard_deadline', 'raw': raw})
    if res['invalid']:
        _MODULE_LOG.debug('[Server] invalid shutdown hard deadline %r: %s', raw, res['error'])
    return res['value']


def http_keep_alive_timeout_seconds() -> float:
    """Return bounded idle HTTP retention; active SSE is unaffected."""
    raw = os.environ.get('TOFU_HTTP_KEEP_ALIVE_SECS', '') or '15'
    res = _rust_call('server.shutdown.clamp_budget', {'kind': 'keep_alive', 'raw': raw})
    if res['invalid']:
        _MODULE_LOG.debug('[Server] invalid HTTP keep-alive timeout %r: %s', raw, res['error'])
    return res['value']


def start_shutdown_hard_deadline(
    shutdown_requested: Any, *, timeout: float | None = None,
    exit_fn: Any = None, timer_factory: Any = None,
    logger: logging.Logger | None = None,
) -> Any:
    """Arm a process-scoped daemon backstop for graceful shutdown."""
    delay = shutdown_hard_deadline_seconds() if timeout is None else max(0.0, float(timeout))
    exit_now = os._exit if exit_fn is None else exit_fn
    make_timer = threading.Timer if timer_factory is None else timer_factory
    log = logger or logging.getLogger('server')

    def enforce_deadline() -> None:
        if not shutdown_requested.is_set():
            return
        _shutdown_timing_to_stderr('graceful shutdown exceeded %.1fs hard deadline; forcing exit' % delay)
        try:
            import faulthandler
            faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
        except (OSError, ValueError, RuntimeError):
            pass
        log.critical(
            '[Server] Graceful shutdown exceeded %.1fs hard deadline; '
            'forcing process exit so the supervisor can restore service.',
            delay,
        )
        exit_now(1)

    timer = make_timer(delay, enforce_deadline)
    timer.daemon = True
    timer.start()
    return timer


def request_graceful_shutdown(
    shutdown_requested: Any, *, timer_starter: Any = None,
    mark_clean_fn: Any = None, logger: logging.Logger | None = None,
    reason: str = 'signal',
) -> Any:
    """Request shutdown and arm recovery before best-effort marker I/O."""
    log = logger or logging.getLogger('server')
    start_timer = start_shutdown_hard_deadline if timer_starter is None else timer_starter
    shutdown_requested.set()
    timer = start_timer(shutdown_requested, logger=log)
    try:
        if mark_clean_fn is None:
            from lib.shutdown_marker import mark_clean as mark_clean_fn
        mark_clean_fn(reason)
    except Exception as exc:
        log.warning('[Server] mark_clean(%s) failed: %s', reason, exc)
    return timer


def exit_after_completed_lifespan(
    app: Any, *, run_exit_handlers: Any = None, exit_fn: Any = None,
) -> bool:
    """End the serving process once its lifespan stopped every owner cleanly."""
    lifecycle = getattr(app, 'extensions', {}).get('tofu_lifecycle') or {}
    if not _rust_call('server.shutdown.should_exit_after_lifespan', {'lifecycle': lifecycle}, sanitize=True):
        return False
    if run_exit_handlers is None:
        import atexit
        run_exit_handlers = atexit._run_exitfuncs
    run_exit_handlers()
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except Exception as exc:
            _MODULE_LOG.debug('flush %s before exit failed: %s', stream, exc)
    (os._exit if exit_fn is None else exit_fn)(0)
    return True


def _shutdown_timing_to_stderr(line: str) -> None:
    """Mirror one shutdown-timing line to the terminal/captured console."""
    try:
        stamp = time.strftime('%H:%M:%S')
        sys.stderr.write(f'\033[36m[Server {stamp}] {line}\033[0m\n')
        sys.stderr.flush()
    except Exception as exc:
        _MODULE_LOG.debug('emit shutdown timing failed: %s', exc)


class ShutdownRequest(threading.Event):
    """A process shutdown flag whose ``set`` also wakes the loops awaiting it."""

    def __init__(self) -> None:
        super().__init__()
        self._waiters_lock = threading.Lock()
        self._waiters: list[tuple[asyncio.AbstractEventLoop, asyncio.Future]] = []

    def set(self) -> None:
        super().set()
        with self._waiters_lock:
            waiters, self._waiters = self._waiters, []
        for loop, future in waiters:
            try:
                loop.call_soon_threadsafe(_resolve_waiter, future)
            except RuntimeError:
                pass

    async def wait_async(self) -> None:
        loop = asyncio.get_running_loop()
        future = loop.create_future()
        with self._waiters_lock:
            if self.is_set():
                return
            self._waiters.append((loop, future))
        try:
            await future
        finally:
            with self._waiters_lock:
                if (loop, future) in self._waiters:
                    self._waiters.remove((loop, future))


def _resolve_waiter(future: asyncio.Future) -> None:
    if not future.done():
        future.set_result(None)


async def wait_for_shutdown_trigger(
    shutdown_requested: ShutdownRequest | asyncio.Event,
    *, logger: logging.Logger | None = None, close_push_clients: Any = None,
) -> None:
    """Wake push sockets before Hypercorn begins its connection drain."""
    if isinstance(shutdown_requested, asyncio.Event):
        await shutdown_requested.wait()
    else:
        await shutdown_requested.wait_async()
    _shutdown_timing_to_stderr('shutdown trigger observed by serving loop')
    log = logger or logging.getLogger('server')
    try:
        if close_push_clients is None:
            from lib.agent_core.push import hub
            close_push_clients = hub.close_clients_for_shutdown
        closed = close_push_clients()
        if closed:
            log.info('[Server] Closed %d push connection(s) before Hypercorn drain', closed)
    except Exception:
        log.exception('[Server] Failed to close push connections before drain')


async def _begin_stopping_process_background_services(app, log: logging.Logger) -> None:
    from lib.server.server_background_services import begin_stopping_registered_background_services
    try:
        asked = await asyncio.to_thread(begin_stopping_registered_background_services, app)
    except Exception as exc:
        log.warning('[Server] background-service stop requests failed: %s', exc)
        return
    if asked:
        log.info('[Server] asked %d background owner(s) to begin stopping', asked)


async def _stop_process_background_services(app, log: logging.Logger) -> None:
    """Join process/plugin-owned workers; raise ``BackgroundOwnersStillLive`` for late ones."""
    from lib.server.server_background_services import (
        LATE_OWNERS_KEY, STOPPING_OWNER_KEY, BackgroundOwnersStillLive,
        LateBackgroundOwner, stop_registered_background_services,
    )
    service_stop_started = time.monotonic()
    try:
        await asyncio.to_thread(
            _call_within_wall_deadline, PROCESS_BACKGROUND_STOP_SECONDS,
            stop_registered_background_services, app, timeout=2.0)
    except TimeoutError as timeout:
        fmt = _rust_call('server.shutdown.format_background_timeout', {
            'owner': app.extensions.get(STOPPING_OWNER_KEY),
            'budget_seconds': PROCESS_BACKGROUND_STOP_SECONDS,
        })
        late = BackgroundOwnersStillLive(
            (LateBackgroundOwner(fmt['owner'], writes_storage=True),),
            detail=fmt['detail'])
        log.warning('[Server] %s', late)
        _shutdown_timing_to_stderr(str(late))
        raise late from timeout
    except Exception as exc:
        log.warning('[Server] process background shutdown failed: %s', exc)
        raise
    if app.extensions.get('tofu_registered_background_services'):
        late = BackgroundOwnersStillLive(app.extensions.get(LATE_OWNERS_KEY) or (
            LateBackgroundOwner('an unnamed owner', writes_storage=True),))
        log.warning('[Server] %s', late)
        _shutdown_timing_to_stderr(str(late))
        raise late
    elapsed = time.monotonic() - service_stop_started
    log.info('[Server] process background services stop took %.1fs', elapsed)
    if elapsed >= 0.5:
        _shutdown_timing_to_stderr(f'process background services stop took {elapsed:.1f}s')


async def _stop_storage_boundary_for_shutdown(log: logging.Logger) -> bool:
    """Release storage and certify that a pending re-exec may proceed."""
    try:
        from lib.storage import stop_storage
        started = time.monotonic()
        storage_timeout = _rust_call('server.shutdown.storage_timeout_seconds', {
            'hard_deadline': shutdown_hard_deadline_seconds(),
        })
        await asyncio.to_thread(stop_storage, timeout=storage_timeout)
        elapsed = time.monotonic() - started
        log.info('[Server] storage boundary stop took %.1fs', elapsed)
        _shutdown_timing_to_stderr(f'storage boundary stop took {elapsed:.1f}s')
    except Exception as exc:
        log.warning('[Server] storage sidecar shutdown failed: %s', exc)
        return False

    from lib.server.server_reexec import confirm_server_reexec_storage_boundary_released
    if confirm_server_reexec_storage_boundary_released():
        log.info('[Restart] Storage boundary released; in-place re-exec certified')
    return True


async def _run_post_background_steps(log: logging.Logger) -> None:
    for spec in _rust_call('server.shutdown.post_background_steps', {}):
        kind = spec['kind']
        try:
            if kind == 'import_call':
                fn = getattr(importlib.import_module(spec['module']), spec['attr'])
                opts = {} if spec['timeout'] is None else {'timeout': spec['timeout']}
                await asyncio.to_thread(fn, **opts)
            elif kind == 'import_attr_call':
                obj = getattr(importlib.import_module(spec['module']), spec['obj'])
                fn = getattr(obj, spec['attr'])
                opts = {} if spec['timeout'] is None else {'timeout': spec['timeout']}
                await asyncio.to_thread(fn, **opts)
            elif kind == 'import_call_warn_false':
                fn = getattr(importlib.import_module(spec['module']), spec['attr'])
                if not await asyncio.to_thread(fn, timeout=spec['timeout']):
                    log.warning('%s', spec['warn_false'])
            elif kind == 'async_import_call':
                await getattr(importlib.import_module(spec['module']), spec['attr'])()
            elif kind == 'get_store_close':
                store = getattr(importlib.import_module(spec['module']), spec['attr'])()
                close_fn = getattr(store, 'close', None)
                if callable(close_fn):
                    await asyncio.to_thread(close_fn)
            elif kind == 'loaded_module':
                await asyncio.to_thread(_shutdown_loaded_module, spec['module'], spec['attr'])
            elif kind == 'import_call_pair':
                mod = importlib.import_module(spec['module'])
                await asyncio.to_thread(getattr(mod, spec['first']), timeout=spec['first_timeout'])
                await asyncio.to_thread(getattr(mod, spec['second']), timeout=spec['second_timeout'])
        except Exception as exc:
            log.warning('[Server] %s failed: %s', spec['label'], exc)


async def shutdown_production_runtime(
    shutdown_requested: Any, *, app: Any = None, logger: logging.Logger | None = None,
) -> None:
    """Quiesce tasks and close loop-owned resources before executor teardown."""
    from lib.server.server_background_services import BackgroundOwnersStillLive
    log = logger or logging.getLogger(__name__)
    shutdown_started = time.monotonic()
    storage_fence = None
    _shutdown_timing_to_stderr('production runtime shutdown begin')
    try:
        from lib.tasks_pkg.manager import quiesce_running_tasks
        quiesced = quiesce_running_tasks(reason='server_shutdown')
    except Exception as exc:
        log.warning('[Server] task quiesce failed: %s', exc)
        quiesced = 0
    if app is not None:
        await _begin_stopping_process_background_services(app, log)
    native_host = getattr(app, 'extensions', {}).get('tofu_native_host')
    if native_host is not None:
        await native_host.close()
    try:
        from lib.scheduler.timer import shutdown_timer_watchers
        await asyncio.to_thread(shutdown_timer_watchers)
    except Exception as exc:
        log.warning('[Server] timer watcher shutdown failed: %s', exc)
        raise

    raw_drain = os.environ.get('TOFU_SHUTDOWN_DRAIN_SECS', '') or '3'
    drain_res = _rust_call('server.shutdown.clamp_budget', {'kind': 'drain', 'raw': raw_drain})
    if drain_res['invalid']:
        log.debug('[Server] bad TOFU_SHUTDOWN_DRAIN_SECS, using 3.0: %s', drain_res['error'])
    drain_seconds = drain_res['value']
    if quiesced and drain_seconds > 0:
        log.info('[Server] Draining %d aborted task(s) up to %.0fs before PG stop…', quiesced, drain_seconds)
        try:
            sys.stderr.write(
                '\033[33m[Server] Waiting up to %.0fs for %d running task(s) to stop (Ctrl+C to skip)…\033[0m\n'
                % (drain_seconds, quiesced))
            sys.stderr.flush()
        except Exception as exc:
            log.debug('[Server] shutdown console notice failed: %s', exc)
        deadline = time.monotonic() + drain_seconds
        try:
            from lib.tasks_pkg.manager.runtime import chat_task_runtime
            while time.monotonic() < deadline:
                if sum(1 for task in chat_task_runtime.snapshot() if task.get('status') == 'running') == 0:
                    break
                await asyncio.sleep(0.25)
        except Exception as exc:
            log.warning('[Server] shutdown drain wait failed: %s', exc)

    try:
        await asyncio.to_thread(_shutdown_loaded_module,
                                'lib.translate.incremental', 'shutdown_incremental_translations')
    except Exception as exc:
        log.warning('[Server] incremental translation shutdown failed: %s', exc)
        raise
    try:
        paper_builds = sys.modules.get('lib.paper.builds.runtime')
        if paper_builds is not None:
            await asyncio.to_thread(paper_builds.shutdown_builds)
    except Exception as exc:
        log.warning('[Server] paper build shutdown failed: %s', exc)
    try:
        from lib.search.search_runtime import shutdown_search_browser_runtime
        await asyncio.to_thread(shutdown_search_browser_runtime)
    except Exception as exc:
        log.warning('[Server] search browser shutdown failed: %s', exc)
        raise
    await _stop_independent_producers(log)
    try:
        if 'lib.cgroup_guard' in sys.modules:
            from lib.cgroup_guard import stop_monitor
            await asyncio.to_thread(stop_monitor, timeout=2.0)
    except Exception as exc:
        log.warning('[Server] cgroup monitor stop failed: %s', exc)
    if app is not None:
        office_facts = sys.modules.get('lib.router.office_facts')
        if office_facts is not None:
            await asyncio.to_thread(office_facts.stop)
        delivery_runtime = sys.modules.get('lib.conversation_sync.delivery_runtime')
        if delivery_runtime is not None:
            await asyncio.to_thread(delivery_runtime.stop, app)
        try:
            worker_runtime = sys.modules.get('lib.durable_worker.runtime')
            if worker_runtime is not None:
                await asyncio.to_thread(worker_runtime.stop_workers, app)
        except Exception as exc:
            log.warning('[Server] durable worker stop failed: %s', exc)
            raise
        try:
            await _stop_process_background_services(app, log)
        except BackgroundOwnersStillLive as late:
            storage_fence = late if late.fences_storage else None

    await _run_post_background_steps(log)
    if storage_fence is not None:
        raise storage_fence
    await _stop_storage_boundary_for_shutdown(log)
    total = time.monotonic() - shutdown_started
    log.info('[Server] production runtime shutdown took %.1fs', total)
    _shutdown_timing_to_stderr(f'production runtime shutdown took {total:.1f}s')


__all__ = [
    'exit_after_completed_lifespan', 'graceful_shutdown_signals',
    'http_keep_alive_timeout_seconds', 'request_graceful_shutdown',
    'shutdown_hard_deadline_seconds', 'shutdown_production_runtime',
    'start_shutdown_hard_deadline', 'ShutdownRequest', 'wait_for_shutdown_trigger',
]
