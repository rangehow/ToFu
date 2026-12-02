"""Resident headless application host, bound to its verified lifecycle manager.

This process uses the common application lifespan. It creates no HTTP listener,
task registry or invocation loop. The manager alone holds an inherited pipe's
writer; EOF wakes shutdown on manager exit and manager exec preserves it.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import logging
import os
from pathlib import Path
import signal
import threading

from serverctl_pkg.execution_service import RECORD_FORMAT
from serverctl_pkg.execution_plan import (
    ExecutionSourceChanged, SOURCE_CHANGED_BEFORE_BOOT, SOURCE_FIELDS, require_plan_match,
)
from serverctl_pkg.resident_service import (
    await_published_record, manager_control_matches, process_matches, write_record,
)


def create_application(shutdown_requested, plan):
    from serverctl_pkg.execution_plan import prepare_launch_policy, prepare_plan
    project = Path(os.environ['TOFU_PROJECT_PATH'])
    environment = dict(os.environ)
    require_plan_match(plan, prepare_plan(project, environment), stage='after preparation')
    from runtime_guards import load_deployment_configuration
    if load_deployment_configuration().process_role != 'execution':
        raise RuntimeError('Resident execution requires the execution process role')
    import server
    from lib.runtime.pinned_import_source import PinnedImportSource
    pins = PinnedImportSource(server._APPLICATION_IMPORT_ROOTS)
    pins.install()
    try:
        retained = pins.freeze()
        require_plan_match(plan, {**plan, **retained}, stage='while retaining source')
        # ``import server`` already assembled the module application with the
        # composition server.py serves; a second create_app() would rebuild
        # every blueprint and route rule only to leave the first unused.
        app = server.app
        server.register_server_runtime_lifecycle(app, shutdown_requested=shutdown_requested)
        # Same source owner as server.py/asgi.py. Preserve __file__ paths and
        # lazy optional imports; finish current sweeps before admitting work.
        pins.join()
        # Running Turns is this host's whole work, so its executor is part of
        # the application here, not a lazy import the first Turn after a boot
        # pays for (the API host never imports it).
        import lib.tasks_pkg.orchestrator.api  # noqa: F401
        import lib.llm.stream  # noqa: F401
        # Retained pins equal the plan (checked above), so a checkout that still
        # holds them holds the plan; only a changed checkout is re-hashed.
        stage = 'during application construction'
        if pins.unchanged_since_freeze():
            require_plan_match(plan, {**prepare_launch_policy(project, environment),
                                      **{field: plan.get(field) for field in SOURCE_FIELDS}}, stage=stage)
        else:
            require_plan_match(plan, prepare_plan(project, environment), stage=stage)
        app.extensions['tofu_execution_import_source'] = pins
        app.extensions['tofu_execution_retained_source_fingerprint'] = retained
        return app
    except BaseException:
        pins.join()
        pins.uninstall()
        raise


def _with_source_diagnostic(app, apply, *, manual_detect=None):
    """Report the host's frozen pins, not its loaded code, plan or current checkout."""
    fingerprint = app.extensions.get('tofu_execution_retained_source_fingerprint')

    def dispatch(method, task_id, **kwargs):
        if method == 'manual_detect':
            if manual_detect is None:
                raise PermissionError('Only the scheduler owner receives manual Detect')
            return manual_detect(task_id, **kwargs)
        if method != 'retained_source_fingerprint':
            return apply(method, task_id, **kwargs)
        if fingerprint is None:
            raise RuntimeError('Resident retained-source fingerprint is unavailable')
        return dict(fingerprint)

    return dispatch


async def _run_application(args, record, stopped, shutdown_requested, application_factory):
    from serverctl_pkg.execution_lifespan import run_execution_lifespan
    loop = asyncio.get_running_loop()
    owner_fd = args.manager_fd
    command_controls = None

    def request_stop():
        loop.remove_reader(owner_fd)
        shutdown_requested.set()
        stopped.set()

    async def ready():
        nonlocal command_controls
        from functools import partial
        from lib.scheduler.manual_detect_control import apply_manual_detect
        from lib.tasks_pkg.command_control_transport import CommandControlServer
        from lib.tasks_pkg.command_controls import apply_command_control
        manual_detect = partial(apply_manual_detect, stopping=shutdown_requested)
        command_controls = CommandControlServer(record['serviceId'], _with_source_diagnostic(
            app, apply_command_control, manual_detect=manual_detect))
        record['commandControl'] = await command_controls.start()
        record['state'] = 'ready'
        record['error'] = ''
        write_record(Path(args.state_file), record)

    async def close_controls():
        if command_controls is not None:
            await command_controls.close()

    try:
        loop.add_reader(owner_fd, request_stop)
        if not process_matches(args.manager_pid, args.manager_start):
            request_stop()
        if stopped.is_set():
            return None
        # Imports and app construction may touch the source filesystem. Keep
        # owner-exit notification live; asyncio.run joins this construction.
        try:
            app = await asyncio.to_thread(application_factory, shutdown_requested, record['plan'])
        except ExecutionSourceChanged:
            # This catch ends before startup can admit tasks. A later boot or
            # invocation failure cannot issue the same no-entry witness.
            record['failureKind'] = SOURCE_CHANGED_BEFORE_BOOT
            raise
        # Before startup admits work: the manager that joins this process's
        # exit records it there, so recovery on another host can prove it.
        from lib.process_owner import exit_evidence_dir, process_owner
        record['processOwner'] = process_owner()
        record['exitEvidence'] = exit_evidence_dir()
        write_record(Path(args.state_file), record)
        await run_execution_lifespan(app, stopped, ready, before_shutdown=close_controls)
        return app
    finally:
        loop.remove_reader(owner_fd)


class SignalStop:
    """Runs ``request_stop`` for SIGTERM/SIGINT on a watcher thread, never in the handler.

    A Python signal handler runs on the main thread between bytecodes, also
    while that thread holds a lock. One that sets a ``threading.Event`` can
    re-enter ``Event.set`` (or interrupt the main thread's own ``wait``) with
    the Event's condition lock already held, and the process deadlocks on
    itself. The handler only writes a byte to a pipe.
    """

    def __init__(self, request_stop):
        self._request_stop = request_stop
        self._read, self._write = os.pipe()
        os.set_blocking(self._write, False)
        self._thread = threading.Thread(target=self._watch, name='execution-host-signal-stop',
                                        daemon=True)
        self._thread.start()

    def handler(self, *_args):
        try:
            os.write(self._write, b'\0')
        except BlockingIOError:
            pass  # A full pipe already holds an unread stop request.

    def _watch(self):
        while os.read(self._read, 4096):
            self._request_stop()

    def close(self):
        """Call after the handlers are restored: EOF ends the watcher."""
        os.close(self._write)
        self._thread.join()
        os.close(self._read)


def _end_host(application, state_path, record, *, exit_fn=None):
    """Publish this host's terminal record, then end it without interpreter joins.

    Interpreter finalization joins every non-daemon thread, including demand
    executor carriers whose request was cancelled and whose owner already
    stopped. A host whose record says ``stopped`` then keeps its pid, lease and
    exit evidence alive behind that join, so recovery could never prove its
    exit and the job it had entered retried forever. The API host already ends
    this way (``exit_after_completed_lifespan``); the headless host now uses
    the same owner after publishing the record its manager joins.
    """
    from lib.server.server_shutdown import exit_after_completed_lifespan
    lifecycle = getattr(application, 'extensions', {}).get('tofu_lifecycle') or {}
    # A composition without the shared lifecycle (a controlled test host) has
    # no owner list and reports no shutdown error; only a lifecycle that
    # exists and did not reach `stopped` is an unclean close.
    status = lifecycle.get('status')
    if application is not None and (
            lifecycle.get('shutdown_errors')
            or (status is not None and status != 'stopped')):
        record['state'] = 'failed'
        record['error'] = 'shutdown did not stop every owner cleanly'
        write_record(Path(state_path), record)
        _force_exit(1, exit_fn)
        return
    record['state'], record['error'] = 'stopped', ''
    write_record(Path(state_path), record)
    if application is not None and exit_after_completed_lifespan(
            application, exit_fn=exit_fn):
        return  # The injected exit returned; the real owner exits in-process.
    _force_exit(0, exit_fn)


def _force_exit(status, exit_fn=None):
    """Flush the inherited console and end a host whose record is authoritative."""
    if exit_fn is None:
        import sys
        for stream in (sys.stdout, sys.stderr):
            try:
                stream.flush()
            except Exception:
                pass
        exit_fn = os._exit
    exit_fn(status)


def serve(args, *, application_factory=create_application):
    from lib.agent_core.abort_signal import AbortSignal

    shutdown_requested = AbortSignal()
    stopped = asyncio.Event()
    event_loop = None
    loop_lock = threading.Lock()

    def request_stop():
        shutdown_requested.set()
        with loop_lock:
            if event_loop is None:
                stopped.set()
            else:
                event_loop.call_soon_threadsafe(stopped.set)

    async def run():
        nonlocal event_loop
        with loop_lock:
            event_loop = asyncio.get_running_loop()
        try:
            return await _run_application(args, record, stopped, shutdown_requested,
                                          application_factory)
        finally:
            with loop_lock:
                event_loop = None

    signal_stop = SignalStop(request_stop)
    previous = {sig: signal.signal(sig, signal_stop.handler)
                for sig in (signal.SIGTERM, signal.SIGINT)}
    record = {}
    failed = False
    try:
        os.fstat(args.lease_fd)
        record = await_published_record(Path(args.state_file), service_id=args.service_id,
            manager_pid=args.manager_pid, manager_start=args.manager_start,
            record_format=RECORD_FORMAT, stopped=shutdown_requested)
        if not record:
            return 1
        if not manager_control_matches(record, args.manager_fd, write=False):
            raise RuntimeError('Execution manager control identity does not match its record')
        application = asyncio.run(run())
        # The drain finished: a deliberate stop, never a crash the next boot
        # must count toward the restart-storm guard.
        from lib.shutdown_marker import mark_drained
        mark_drained()
        _end_host(application, args.state_file, record)
        return 0
    except BaseException as error:
        failed = True
        if record:
            record['state'] = 'failed'
            record['error'] = f'{type(error).__name__}: {str(error)[:300]}'
            write_record(Path(args.state_file), record)
        logging.exception('resident execution host failed')
        return 1
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)
        signal_stop.close()
        os.close(args.lease_fd)
        os.close(args.manager_fd)
        if failed:
            # The failed record is authoritative; do not let interpreter
            # finalization keep a dead host's pid and lease alive.
            _force_exit(1)


def main(*, application_factory=create_application):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--plan', action='store_true')
    parser.add_argument('--plan-output')
    parser.add_argument('--service-id')
    parser.add_argument('--manager-pid', type=int)
    parser.add_argument('--manager-start', type=int)
    parser.add_argument('--manager-fd', type=int)
    parser.add_argument('--lease-fd', type=int)
    parser.add_argument('--state-file')
    args = parser.parse_args()
    if args.plan:
        from serverctl_pkg.execution_plan import prepare_plan
        plan = prepare_plan(Path(os.environ.get('TOFU_PROJECT_PATH', os.getcwd())), dict(os.environ))
        if args.plan_output:
            from lib.json_store import write_json_atomic
            write_json_atomic(args.plan_output, plan, mode=0o600)
        else:
            print(json.dumps(plan))
        return 0
    if any(getattr(args, name) is None for name in (
            'service_id', 'manager_pid', 'manager_start', 'manager_fd', 'lease_fd', 'state_file')):
        parser.error('service ownership arguments are required')
    from serverctl_pkg.runtime_replica import hold_process_leases
    hold_process_leases()
    return serve(args, application_factory=application_factory)


if __name__ == '__main__':
    raise SystemExit(main())
