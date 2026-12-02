"""Resident headless application host, bound to its verified lifecycle manager."""
from __future__ import annotations

import argparse
import asyncio
import json
import logging
import os
from pathlib import Path
import signal
import threading

from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.execution_plan import ExecutionSourceChanged, SOURCE_CHANGED_BEFORE_BOOT, SOURCE_FIELDS, require_plan_match
from serverctl_pkg.execution_service import RECORD_FORMAT
from serverctl_pkg.resident_service import await_published_record, manager_control_matches, process_matches, write_record


def create_application(shutdown_requested, plan):
    from serverctl_pkg.execution_plan import prepare_launch_policy, prepare_plan
    project, env = Path(os.environ['TOFU_PROJECT_PATH']), dict(os.environ)
    require_plan_match(plan, prepare_plan(project, env), stage='after preparation')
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
        app = server.app
        server.register_server_runtime_lifecycle(app, shutdown_requested=shutdown_requested)
        pins.join()
        import lib.tasks_pkg.orchestrator.api  # noqa: F401
        import lib.llm.stream  # noqa: F401
        actual = ({**prepare_launch_policy(project, env), **{f: plan.get(f) for f in SOURCE_FIELDS}}
                  if pins.unchanged_since_freeze() else prepare_plan(project, env))
        require_plan_match(plan, actual, stage='during application construction')
        app.extensions['tofu_execution_import_source'] = pins
        app.extensions['tofu_execution_retained_source_fingerprint'] = retained
        return app
    except BaseException:
        pins.join()
        pins.uninstall()
        raise


def _with_source_diagnostic(app, apply, *, manual_detect=None):
    fp = app.extensions.get('tofu_execution_retained_source_fingerprint')

    def dispatch(method, task_id, **kwargs):
        if method == 'manual_detect':
            if manual_detect is None:
                raise PermissionError('Only the scheduler owner receives manual Detect')
            return manual_detect(task_id, **kwargs)
        if method != 'retained_source_fingerprint':
            return apply(method, task_id, **kwargs)
        if fp is None:
            raise RuntimeError('Resident retained-source fingerprint is unavailable')
        return dict(fp)

    return dispatch


async def _run_application(args, record, stopped, shutdown_requested, application_factory):
    from serverctl_pkg.execution_lifespan import run_execution_lifespan
    loop, owner_fd, controls = asyncio.get_running_loop(), args.manager_fd, None

    def request_stop():
        loop.remove_reader(owner_fd)
        shutdown_requested.set()
        stopped.set()

    async def ready():
        nonlocal controls
        from functools import partial
        from lib.scheduler.manual_detect_control import apply_manual_detect
        from lib.tasks_pkg.command_control_transport import CommandControlServer
        from lib.tasks_pkg.command_controls import apply_command_control
        controls = CommandControlServer(record['serviceId'], _with_source_diagnostic(
            app, apply_command_control, manual_detect=partial(apply_manual_detect, stopping=shutdown_requested)))
        record.update(commandControl=await controls.start(), state='ready', error='')
        write_record(Path(args.state_file), record)

    async def close_controls():
        if controls is not None:
            await controls.close()

    try:
        loop.add_reader(owner_fd, request_stop)
        if not process_matches(args.manager_pid, args.manager_start):
            request_stop()
        if stopped.is_set():
            return None
        try:
            app = await asyncio.to_thread(application_factory, shutdown_requested, record['plan'])
        except ExecutionSourceChanged:
            record['failureKind'] = SOURCE_CHANGED_BEFORE_BOOT
            raise
        from lib.process_owner import exit_evidence_dir, process_owner
        record.update(processOwner=process_owner(), exitEvidence=exit_evidence_dir())
        write_record(Path(args.state_file), record)
        await run_execution_lifespan(app, stopped, ready, before_shutdown=close_controls)
        return app
    finally:
        loop.remove_reader(owner_fd)


class SignalStop:
    def __init__(self, request_stop):
        self._request_stop = request_stop
        self._read, self._write = os.pipe()
        os.set_blocking(self._write, False)
        self._thread = threading.Thread(target=self._watch, name='execution-host-signal-stop', daemon=True)
        self._thread.start()

    def handler(self, *_args):
        try:
            os.write(self._write, b'\0')
        except BlockingIOError:
            pass

    def _watch(self):
        while os.read(self._read, 4096):
            self._request_stop()

    def close(self):
        os.close(self._write)
        self._thread.join()
        os.close(self._read)


def _end_host(application, state_path, record, *, exit_fn=None):
    from lib.server.server_shutdown import exit_after_completed_lifespan
    lc = getattr(application, 'extensions', {}).get('tofu_lifecycle') or {}
    v = _rust_call('serverctl_eh_end_verdict', {'has_app': application is not None, 'has_shutdown_errors': bool(lc.get('shutdown_errors')), 'lifecycle_status': lc.get('status')})
    record['state'], record['error'] = v['state'], v['error']
    write_record(Path(state_path), record)
    if v['try_lifespan_exit'] and exit_after_completed_lifespan(application, exit_fn=exit_fn):
        return
    _force_exit(v['exit_code'], exit_fn)


def _force_exit(status, exit_fn=None):
    if exit_fn is None:
        import sys
        for s in (sys.stdout, sys.stderr):
            try:
                s.flush()
            except Exception:
                pass
        exit_fn = os._exit
    exit_fn(status)


def serve(args, *, application_factory=create_application):
    from lib.agent_core.abort_signal import AbortSignal
    shutdown_requested, stopped, event_loop, loop_lock = AbortSignal(), asyncio.Event(), None, threading.Lock()

    def request_stop():
        shutdown_requested.set()
        with loop_lock:
            stopped.set() if event_loop is None else event_loop.call_soon_threadsafe(stopped.set)

    async def run():
        nonlocal event_loop
        with loop_lock:
            event_loop = asyncio.get_running_loop()
        try:
            return await _run_application(args, record, stopped, shutdown_requested, application_factory)
        finally:
            with loop_lock:
                event_loop = None

    sig_stop = SignalStop(request_stop)
    prev = {sig: signal.signal(sig, sig_stop.handler) for sig in (signal.SIGTERM, signal.SIGINT)}
    record, failed = {}, False
    try:
        os.fstat(args.lease_fd)
        record = await_published_record(Path(args.state_file), service_id=args.service_id, manager_pid=args.manager_pid,
                                        manager_start=args.manager_start, record_format=RECORD_FORMAT, stopped=shutdown_requested)
        if not record:
            return 1
        if not manager_control_matches(record, args.manager_fd, write=False):
            raise RuntimeError('Execution manager control identity does not match its record')
        app = asyncio.run(run())
        from lib.shutdown_marker import mark_drained
        mark_drained()
        _end_host(app, args.state_file, record)
        return 0
    except BaseException as err:
        failed = True
        if record:
            record.update(state='failed', error=f'{type(err).__name__}: {str(err)[:300]}')
            write_record(Path(args.state_file), record)
        logging.exception('resident execution host failed')
        return 1
    finally:
        for sig, h in prev.items():
            signal.signal(sig, h)
        sig_stop.close()
        os.close(args.lease_fd)
        os.close(args.manager_fd)
        if failed:
            _force_exit(1)


def main(*, application_factory=create_application):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--plan', action='store_true')
    for f in ('--plan-output', '--service-id', '--state-file'):
        p.add_argument(f)
    for f in ('--manager-pid', '--manager-start', '--manager-fd', '--lease-fd'):
        p.add_argument(f, type=int)
    args = p.parse_args()
    if args.plan:
        from serverctl_pkg.execution_plan import prepare_plan
        plan = prepare_plan(Path(os.environ.get('TOFU_PROJECT_PATH', os.getcwd())), dict(os.environ))
        if args.plan_output:
            from lib.json_store import write_json_atomic
            write_json_atomic(args.plan_output, plan, mode=0o600)
        else:
            print(json.dumps(plan))
        return 0
    if any(getattr(args, n) is None for n in ('service_id', 'manager_pid', 'manager_start', 'manager_fd', 'lease_fd', 'state_file')):
        p.error('service ownership arguments are required')
    from serverctl_pkg.runtime_replica import hold_process_leases
    hold_process_leases()
    return serve(args, application_factory=application_factory)


if __name__ == '__main__':
    raise SystemExit(main())
