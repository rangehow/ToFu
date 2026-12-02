"""Manager ownership of resident process identity, launch lease and joined stop."""
from __future__ import annotations

import logging
import os
from pathlib import Path
import signal
import socket
import stat
import subprocess
import time
import uuid

from serverctl_pkg._rust_bridge import call as _rust_call


read_record = lambda path, *, record_format: _rust_call('serverctl_rs_read_record', {'path': str(path), 'record_format': record_format})


def process_matches(pid: int, ticks: int) -> bool:
    from server_manager import pid_is_alive, proc_start_ticks
    return type(pid) is int and type(ticks) is int and pid > 0 and ticks > 0 and pid_is_alive(pid) and proc_start_ticks(pid) == ticks


def manager_control_matches(record: dict, descriptor: int, *, write: bool) -> bool:
    import fcntl
    ctrl = record.get('managerControl')
    if not isinstance(ctrl, dict) or type(descriptor) is not int or descriptor < 0:
        return False
    try:
        info = os.fstat(descriptor)
        mode = fcntl.fcntl(descriptor, fcntl.F_GETFL) & os.O_ACCMODE
        return (stat.S_ISFIFO(info.st_mode) and info.st_dev == ctrl.get('device') and info.st_ino == ctrl.get('inode')
                and mode == (os.O_WRONLY if write else os.O_RDONLY))
    except OSError:
        return False


def close_manager_control(record: dict) -> None:
    if record.get('managerPid') != os.getpid() or not process_matches(os.getpid(), record.get('managerStartTime')):
        return
    ctrl = record.get('managerControl') or {}
    if isinstance(ctrl, dict) and manager_control_matches(record, ctrl.get('fd'), write=True):
        os.close(ctrl.get('fd'))


def host_matches(record: dict, *, host_module: str) -> bool:
    if record.get('host') != socket.gethostname() or not process_matches(record.get('pid'), record.get('processStartTime')):
        return False
    sid = record.get('serviceId')
    return isinstance(sid, str) and bool(_rust_call('serverctl_rs_host_cmdline_matches', {'pid': record['pid'], 'host_module': host_module, 'service_id': sid}))


def write_record(path: Path, record: dict) -> None:
    from lib.json_store import write_json_atomic
    write_json_atomic(str(path), record, mode=0o600)


def await_published_record(state_path: Path, *, service_id: str, manager_pid: int,
                           manager_start: int, record_format: str, stopped) -> dict:
    deadline = time.monotonic() + 10.0
    while process_matches(manager_pid, manager_start) and not stopped.is_set() and time.monotonic() < deadline:
        rec = read_record(state_path, record_format=record_format)
        if rec.get('serviceId') == service_id and rec.get('pid') == os.getpid():
            return rec if (rec.get('managerPid') == manager_pid and rec.get('managerStartTime') == manager_start) else {}
        stopped.wait(0.05)
    return {}


class ServiceOwnerDraining(RuntimeError):
    """The previous host still holds its lease; it has not finished exiting."""


def acquire_service_lock(path: Path) -> int:
    import fcntl
    fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise RuntimeError('resident service lock is not private')
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise ServiceOwnerDraining('resident service owner is still draining') from exc
        return fd
    except BaseException:
        os.close(fd)
        raise


class ResidentService:
    service_name: str
    state_name: str
    record_format: str
    host_module: str

    def __init__(self, project: str, python: str):
        self.project, self.python, self._process = Path(project).resolve(), python, None
        self.state_path = self.project / 'data' / f'{self.state_name}.json'
        self.lock_path = self.project / 'data' / f'.{self.state_name}.lock'

    identity_fields = lambda self: {}
    result_path = lambda self: str(self.state_path)
    host_matches = lambda self, record: host_matches(record, host_module=self.host_module)
    process_environment = lambda self, environment: dict(environment)
    launch_python = lambda self, plan: self.python
    working_directory = lambda self, plan: self.project
    launch_command = lambda self, plan: ['-m', self.host_module]
    launch_extras = lambda self: ([], ())

    def spawn(self, argv: list[str], *, cwd: Path, env: dict[str, str], log: Path, pass_fds: tuple[int, ...]) -> int:
        with log.open('ab') as out:
            self._process = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out,
                                             stderr=subprocess.STDOUT, start_new_session=True, close_fds=True, pass_fds=pass_fds)
        return self._process.pid

    def record(self) -> dict:
        rec = read_record(self.state_path, record_format=self.record_format)
        if rec.get('projectPath') != str(self.project) or any(rec.get(k) != v for k, v in self.identity_fields().items()):
            return {}
        return rec

    def needs_replacement(self, plan: dict | None, *, reset_failed: bool = False) -> bool:
        return bool(_rust_call('serverctl_rs_needs_replacement', {'record': self.record(), 'plan': plan, 'reset_failed': bool(reset_failed)}))

    def _stop_refusal(self, record: dict) -> str:
        host_ok = bool(record.get('host') in (None, socket.gethostname()) and self.host_matches(record))
        mgr_alive = bool(host_ok and record.get('managerPid') != os.getpid() and process_matches(record.get('managerPid'), record.get('managerStartTime')))
        return _rust_call('serverctl_rs_stop_refusal', {'service_name': self.service_name, 'hostname': socket.gethostname(),
                                                        'my_pid': os.getpid(), 'record': record, 'host_matched': host_ok, 'manager_alive': mgr_alive})

    def _ensure_refusal(self, plan: dict, record: dict) -> str:
        host_ok = bool(record.get('host') in (None, socket.gethostname()) and self.host_matches(record))
        mgr_alive = bool(host_ok and record.get('managerPid') == os.getpid() and process_matches(record.get('managerPid'), record.get('managerStartTime')))
        ctrl = record.get('managerControl')
        ctrl_ok = (ctrl is None or (isinstance(ctrl, dict) and manager_control_matches(record, ctrl.get('fd'), write=True))) if host_ok else True
        return _rust_call('serverctl_rs_ensure_refusal', {'service_name': self.service_name, 'hostname': socket.gethostname(),
                                                          'my_pid': os.getpid(), 'record': record, 'plan': plan,
                                                          'host_matched': host_ok, 'manager_alive': mgr_alive, 'control_matched': ctrl_ok})

    def replacement_refusal(self, plan: dict | None, *, replace: bool) -> str:
        rec = self.record()
        return self._stop_refusal(rec) if replace else (self._ensure_refusal(plan, rec) if plan else '')

    def ensure(self, plan: dict, environment: dict[str, str]) -> str:
        rec = self.record()
        if refusal := self._ensure_refusal(plan, rec):
            raise RuntimeError(refusal)
        if self.host_matches(rec):
            return self.result_path()
        self.state_path.parent.mkdir(parents=True, exist_ok=True)
        fd = acquire_service_lock(self.lock_path)
        mr = mw = None
        published = False
        try:
            close_manager_control(rec)
            mr, mw = os.pipe()
            os.set_inheritable(mw, True)
            ci = os.fstat(mw)
            from server_manager import proc_start_ticks
            sid, mt = uuid.uuid4().hex, proc_start_ticks(os.getpid())
            if mt is None:
                raise RuntimeError(f'{self.service_name} requires verifiable manager process identity')
            log = self.project / 'logs/server-console.log'
            log.parent.mkdir(parents=True, exist_ok=True)
            extra_args, extra_fds = self.launch_extras()
            argv = _rust_call('serverctl_rs_ensure_spec', {
                'phase': 'argv', 'launch_python': self.launch_python(plan), 'launch_command': self.launch_command(plan),
                'service_id': sid, 'manager_pid': os.getpid(), 'manager_start': mt, 'manager_fd': mr,
                'lease_fd': fd, 'state_file': str(self.state_path), 'extra_args': extra_args})
            try:
                pid = self.spawn(argv, cwd=self.working_directory(plan), env=self.process_environment(environment), log=log, pass_fds=(fd, mr, *extra_fds))
            finally:
                for extra in extra_fds:
                    os.close(extra)
            rec = _rust_call('serverctl_rs_ensure_spec', {
                'phase': 'record', 'record_format': self.record_format, 'hostname': socket.gethostname(),
                'project': str(self.project), 'identity_fields': self.identity_fields(), 'service_id': sid,
                'pid': pid, 'process_start': proc_start_ticks(pid), 'manager_pid': os.getpid(), 'manager_start': mt,
                'control_fd': mw, 'control_device': ci.st_dev, 'control_inode': ci.st_ino, 'plan': plan})
            try:
                write_record(self.state_path, rec)
                published = True
            except BaseException:
                os.kill(pid, signal.SIGTERM)
                if self._process is not None:
                    self._process.wait(timeout=10)
                raise
            return self.result_path()
        finally:
            os.close(fd)
            if mr is not None:
                os.close(mr)
            if mw is not None and not published:
                os.close(mw)

    def stop(self, timeout: float, *, retire_failed_close: bool = False) -> str:
        rec = self.record()
        if refusal := self._stop_refusal(rec):
            raise RuntimeError(refusal)
        retired, deadline = '', time.monotonic() + timeout
        if self.host_matches(rec):
            os.kill(rec['pid'], signal.SIGTERM)
            while self.host_matches(rec) and time.monotonic() < deadline:
                time.sleep(0.05)
            if self.host_matches(rec):
                if not retire_failed_close:
                    raise RuntimeError(f'{self.service_name} service has not finished draining')
                try:
                    os.kill(rec['pid'], signal.SIGKILL)
                except ProcessLookupError:
                    pass
                retired, deadline = f'did not stop within {timeout:.0f}s; killed', time.monotonic() + timeout
                while self.host_matches(rec) and time.monotonic() < deadline:
                    time.sleep(0.05)
                if self.host_matches(rec):
                    raise ServiceOwnerDraining(f'{self.service_name} service survived SIGKILL')
            if not retired:
                retired = _rust_call('serverctl_rs_stop_evaluate', {
                    'service_name': self.service_name, 'record': rec, 'stopped': self.record(), 'retire_failed_close': retire_failed_close})['retired']
        if self._process is not None and self._process.poll() is not None:
            self._process.wait()
            self._process = None
        if self.lock_path.exists():
            fd = self._acquire_released_lease(deadline if retire_failed_close else None)
            try:
                if rec and self.record().get('serviceId') == rec.get('serviceId'):
                    self._record_exit(rec, deadline)
                    close_manager_control(rec)
                    self.state_path.unlink(missing_ok=True)
            finally:
                os.close(fd)
        return retired

    def _record_exit(self, record: dict, deadline: float) -> None:
        if not _rust_call('serverctl_rs_verify_exit_evidence', {'record': record}):
            return
        from lib.process_owner import record_exit
        while True:
            try:
                record_exit(record['processOwner'], record['exitEvidence'])
                return
            except ValueError as exc:
                if time.monotonic() >= deadline:
                    err = exc
                    break
                time.sleep(0.05)
            except OSError as exc:
                err = exc
                break
        logging.getLogger(__name__).warning('%s exit evidence for pid %s was not recorded: %s', self.service_name, record.get('pid'), err)

    def _acquire_released_lease(self, deadline: float | None) -> int:
        while True:
            try:
                return acquire_service_lock(self.lock_path)
            except ServiceOwnerDraining:
                if deadline is None or time.monotonic() >= deadline:
                    raise
            time.sleep(0.05)
