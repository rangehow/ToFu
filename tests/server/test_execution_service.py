"""Real process retention, manager-death wake and physical execution drain."""
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time

import pytest

from serverctl_pkg.execution_service import ExecutionService
from serverctl_pkg.resident_service import manager_control_matches, process_matches

pytestmark = [
    pytest.mark.api,
    pytest.mark.skipif(not sys.platform.startswith('linux'), reason='Linux process identity required'),
]


class ProbeService(ExecutionService):
    host_module = 'tests.support.execution_host_probe'


def test_control_requires_the_exact_pipe_and_endpoint_direction():
    reader, writer = os.pipe()
    other_reader, other_writer = os.pipe()
    try:
        info = os.fstat(writer)
        record = {'managerControl': {'fd': writer, 'device': info.st_dev, 'inode': info.st_ino}}
        assert manager_control_matches(record, reader, write=False)
        assert manager_control_matches(record, writer, write=True)
        assert not manager_control_matches(record, reader, write=True)
        assert not manager_control_matches(record, other_reader, write=False)
    finally:
        for descriptor in (reader, writer, other_reader, other_writer):
            os.close(descriptor)


def test_a_rust_engine_record_is_matched_by_its_planned_binary(tmp_path):
    """The Rust cutover runs ``tofu-engine serve``, not the Python host module.

    The boot phase's readiness check and every recovery/stop guard share
    ``host_matches``; matching only ``serverctl_pkg.execution_host`` made a
    live, ready Rust engine report "The execution owner is unavailable" and
    left the application in a failed boot phase (2026-12-02).
    """
    from server_manager import proc_start_ticks
    binary = str(tmp_path / 'tofu-engine')
    child = subprocess.Popen(
        [sys.executable, '-c', 'import time; time.sleep(60)', binary, 'serve',
         '--service-id', 'rust-service'],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        service = ExecutionService(str(tmp_path), sys.executable)
        record = {
            'host': socket.gethostname(), 'pid': child.pid,
            'processStartTime': proc_start_ticks(child.pid),
            'serviceId': 'rust-service', 'implementation': 'rust',
            'plan': {'binary': binary}, 'state': 'ready',
        }
        assert service.host_matches(record)
        assert service.readiness_error(record, {}) == ''
        record['implementation'] = 'python'
        assert not service.host_matches(record)
    finally:
        child.kill()
        child.wait()


def wait_for(predicate):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.01)
    raise AssertionError('resident process did not reach the expected state')


def environment(project):
    return {**os.environ, 'TOFU_PROJECT_PATH': str(project),
            'PYTHONPATH': str(Path(__file__).resolve().parents[2])}


def test_execution_survives_reattach_and_stop_waits_for_physical_exit(tmp_path):
    service = ProbeService(str(tmp_path), sys.executable)
    plan = {'application': 'controlled-execution'}
    record = {}
    try:
        service.ensure(plan, environment(tmp_path))
        record = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        assert (tmp_path / 'entered').exists()
        service.ensure(plan, environment(tmp_path))
        assert service.record()['pid'] == record['pid']
        with ThreadPoolExecutor() as pool:
            stopped = pool.submit(service.stop, 30)
            try:
                wait_for(lambda: (tmp_path / 'draining').exists())
                assert not stopped.done()
                assert process_matches(record['pid'], record['processStartTime'])
            finally:
                if service.host_matches(service.record()):
                    os.kill(record['pid'], signal.SIGUSR1)
            stopped.result(30)
        assert (tmp_path / 'exited').exists()
        assert not service.state_path.exists()
    finally:
        remaining = service.record()
        if service.host_matches(remaining):
            os.kill(remaining['pid'], signal.SIGUSR1)
            service.stop(30)


def _stop_releasing_drain(service, record, **options):
    with ThreadPoolExecutor() as pool:
        stopped = pool.submit(service.stop, 30, **options)
        wait_for(lambda: (service.project / 'draining').exists())
        os.kill(record['pid'], signal.SIGUSR1)
        return stopped.result(30)


def test_source_drift_before_boot_recovers_after_physical_exit_without_manual_restart(tmp_path):
    service = ProbeService(str(tmp_path), sys.executable)
    original = {'format': 'tofu.execution-plan/v1', 'python': sys.executable,
        'sourceSha256': 'first', 'sourceFiles': 1, 'environmentFingerprint': 'installed',
        'configurationSha256': 'configuration'}
    current = {**original, 'sourceSha256': 'second'}
    (tmp_path / 'source-generation').write_text('second')
    service.prepare = lambda env: current
    state, observations, failures, dependencies = {}, [], [], []
    clock = [1000.0]

    def account_failure():
        failures.append(clock[0])
        return clock[0], len(failures), len(failures)

    def recover():
        return service.recover(state=state, max_failures=3, clock=lambda: clock[0],
            account_failure=account_failure, retry_delay=lambda *_: 1,
            observe=lambda *value: observations.append(value),
            environment_factory=lambda: environment(tmp_path),
            validate_source_refresh=lambda: dependencies.append('verified'))

    try:
        service.ensure(original, environment(tmp_path))
        first = wait_for(lambda: (value if (value := service.record()).get('state') == 'failed' else None))
        wait_for(lambda: not service.host_matches(first))
        assert first['failureKind'] == 'source_changed_before_boot'
        assert not (tmp_path / 'entered').exists()
        assert not recover()
        assert not recover()
        assert failures == [1000.0]
        clock[0] = 1001.0
        assert not recover()
        second = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        assert second['serviceId'] != first['serviceId']
        assert second['plan'] == current
        assert 'failureKind' not in second
        assert (tmp_path / 'entered').exists()
        assert dependencies == ['verified']
        assert recover()
        assert state['executionRecovery'] == {}
        assert failures == [1000.0]
    finally:
        remaining = service.record()
        if service.host_matches(remaining):
            os.kill(remaining['pid'], signal.SIGUSR1)
        service.stop(30)


def test_failed_close_is_preserved_unless_an_explicit_replacement_retires_it(tmp_path):
    service = ProbeService(str(tmp_path), sys.executable)
    plan = {'application': 'controlled-execution'}
    (tmp_path / 'fail-close').write_text('process background services did not stop')
    try:
        service.ensure(plan, environment(tmp_path))
        first = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        with pytest.raises(RuntimeError, match='shutdown failed: TimeoutError: process background'):
            _stop_releasing_drain(service, first)
        assert not service.host_matches(first)
        assert service.record()['state'] == 'failed'
        with pytest.raises(RuntimeError, match='explicit restart'):
            service.ensure(plan, environment(tmp_path))

        assert service.stop(30) == ''
        (tmp_path / 'draining').unlink()
        service.ensure(plan, environment(tmp_path))
        second = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        retired = _stop_releasing_drain(service, second, retire_failed_close=True)
        assert retired == 'TimeoutError: process background services did not stop'
        assert not process_matches(second['pid'], second['processStartTime'])
        assert not service.state_path.exists()

        (tmp_path / 'fail-close').unlink()
        service.ensure(plan, environment(tmp_path))
        third = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        assert third['serviceId'] not in (first['serviceId'], second['serviceId'])
    finally:
        remaining = service.record()
        if service.host_matches(remaining):
            os.kill(remaining['pid'], signal.SIGUSR1)
            service.stop(30)


def test_manager_exec_retains_execution_and_exit_waits_for_physical_drain(tmp_path):
    program = """import os, signal, sys
from tests.server.test_execution_service import ProbeService, environment
from pathlib import Path
service = ProbeService(sys.argv[1], sys.executable)
service.ensure({'application': 'controlled-execution'}, environment(sys.argv[1]))
if len(sys.argv) == 2:
    os.execv(sys.executable, [sys.executable, __file__, sys.argv[1], 'retained'])
(Path(sys.argv[1]) / 'manager-exec').touch()
signal.pause()
"""
    launcher = tmp_path / 'manager.py'
    launcher.write_text(program)
    manager = subprocess.Popen([sys.executable, str(launcher), str(tmp_path)],
                               env=environment(tmp_path), start_new_session=True)
    service = ProbeService(str(tmp_path), sys.executable)
    record = {}
    try:
        record = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        wait_for(lambda: (tmp_path / 'manager-exec').exists())
        assert not (tmp_path / 'draining').exists()
        manager.kill()
        manager.wait(30)
        wait_for(lambda: (tmp_path / 'draining').exists())
        assert service.record()['state'] != 'stopped'
        with pytest.raises(RuntimeError, match='drained'):
            service.ensure({'application': 'controlled-execution'}, environment(tmp_path))
        os.kill(record['pid'], signal.SIGUSR1)
        wait_for(lambda: not process_matches(record['pid'], record['processStartTime']))
        assert service.record()['state'] == 'stopped'
        assert (tmp_path / 'exited').exists()
        service.stop(30)
    finally:
        if manager.poll() is None:
            manager.kill()
            manager.wait(30)
        remaining = service.record()
        if service.host_matches(remaining):
            os.kill(remaining['pid'], signal.SIGUSR1)
            service.stop(30)


def test_joined_stop_records_the_exit_a_successor_host_reads_as_dead(tmp_path, monkeypatch):
    import lib.process_owner as owners
    service = ProbeService(str(tmp_path), sys.executable)
    env = {**environment(tmp_path), 'TOFU_DATA_DIR': str(tmp_path / 'data')}
    record = {}
    try:
        service.ensure({'application': 'controlled-execution'}, env)
        record = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        owner = record['processOwner']
        assert (owner['pid'], owner['started']) == (record['pid'], str(record['processStartTime']))
        assert record['exitEvidence'] == str(tmp_path / 'data' / 'process-exits')
        assert owners.owner_state(owner) == 'alive'
        _stop_releasing_drain(service, record)
    finally:
        remaining = service.record()
        if service.host_matches(remaining):
            os.kill(remaining['pid'], signal.SIGUSR1)
            service.stop(30)
    here = owners.process_owner()
    monkeypatch.setattr(owners, 'exit_evidence_dir', lambda: record['exitEvidence'])
    monkeypatch.setattr(owners, 'process_owner', lambda: {**here, 'host': 'successor-host'})
    assert owners.owner_state(owner) == 'dead'


def test_exit_record_awaits_the_kernel_proof_of_a_host_still_exiting(tmp_path):
    """2026-11-18 05:13 and 07:17: the stop saw the lease and command line gone
    while the host still ran its last thread (state R), and recorded nothing."""
    import lib.process_owner as owners
    service = ProbeService(str(tmp_path), sys.executable)
    exiting = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(0.5)'])
    try:
        owner = {**owners.process_owner(), 'pid': exiting.pid,
                 'started': owners._started(exiting.pid)}
        record = {'pid': exiting.pid, 'processStartTime': int(owner['started']),
                  'processOwner': owner, 'exitEvidence': str(tmp_path / 'process-exits')}
        assert owners.owner_state(owner) == 'alive'
        service._record_exit(record, time.monotonic() + 30)
        assert list((tmp_path / 'process-exits').iterdir())
    finally:
        exiting.wait(30)


def test_exit_record_gives_up_at_the_stop_deadline(tmp_path, caplog):
    import lib.process_owner as owners
    service = ProbeService(str(tmp_path), sys.executable)
    owner = {**owners.process_owner()}
    record = {'pid': owner['pid'], 'processStartTime': int(owner['started']),
              'processOwner': owner, 'exitEvidence': str(tmp_path / 'process-exits')}
    started = time.monotonic()
    service._record_exit(record, started + 0.3)
    assert time.monotonic() - started < 5
    assert not (tmp_path / 'process-exits').exists()
    assert 'was not recorded' in caplog.text


def test_resident_launch_uses_prepared_interpreter_after_marker_changes(tmp_path):
    import shlex
    service = ProbeService(str(tmp_path), '/unusable-manager/python')
    target = tmp_path / 'prepared-python'
    target.write_text('#!/bin/sh\n'
                      + 'touch ' + shlex.quote(str(tmp_path / 'prepared-interpreter-used')) + '\n'
                      + 'exec ' + shlex.quote(sys.executable) + ' "$@"\n')
    target.chmod(0o755)
    plan = {'python': str(target)}
    (tmp_path / '.tofu_env.json').write_text('{"python": "/later-install/python"}')
    try:
        service.ensure(plan, environment(tmp_path))
        record = wait_for(lambda: (value if (value := service.record()).get('state') == 'ready' else None))
        assert (tmp_path / 'prepared-interpreter-used').exists()
        assert record['plan'] == plan
    finally:
        record = service.record()
        if service.host_matches(record):
            _stop_releasing_drain(service, record)
