#!/usr/bin/env python3
"""Windows branch of ``lib/server_boot/lock.py``, driven by an injectable msvcrt.

The lock module used to skip the instance lock entirely when ``fcntl`` was
unavailable, which is every Windows host: two processes could claim one data
root. These tests install a fake ``msvcrt`` in ``sys.modules``, select the
Windows branch, and check the contract the POSIX ``flock`` path already has:

* a second holder is refused;
* a lock left by an abnormally-exited process is recoverable (Windows releases
  byte-range locks in the kernel, so the stale stamp alone never blocks);
* re-acquiring in the same process is refused until the holder releases;
* no OS primitive, or an unopenable lock file, refuses to run instead of
  silently proceeding unlocked.

This is simulated evidence only: the fake models ``msvcrt.locking`` semantics
(exclusive region per open handle, released on process death). A real Windows
run is still required to exercise the CRT call itself; see the module docstring
of ``_MsvcrtByteRangeLock``.
"""

import errno
import os
import sys

import pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))

pytestmark = pytest.mark.unit


class _Log:
    def __init__(self):
        self.records = []

    def _rec(self, level, msg, *a):
        self.records.append((level, (msg % a) if a else msg))

    def debug(self, m, *a):
        self._rec('debug', m, *a)

    def info(self, m, *a):
        self._rec('info', m, *a)

    def warning(self, m, *a):
        self._rec('warning', m, *a)

    def critical(self, m, *a):
        self._rec('critical', m, *a)

    def has(self, level, needle):
        return any(lv == level and needle in msg for lv, msg in self.records)


class _FakeMsvcrt:
    """Models ``msvcrt.locking``: one owning fd per file region."""

    LK_NBLCK = 2
    LK_UNLCK = 0

    def __init__(self):
        self._owner_fd = {}  # st_ino -> fd holding the region

    def locking(self, fd, mode, nbytes):
        ino = os.fstat(fd).st_ino
        if mode == self.LK_NBLCK:
            if ino in self._owner_fd:
                raise OSError(errno.EACCES, 'region is locked by another handle')
            self._owner_fd[ino] = fd
            return
        if mode == self.LK_UNLCK:
            if self._owner_fd.get(ino) == fd:
                del self._owner_fd[ino]
            return
        raise AssertionError('unexpected locking mode %r' % (mode,))

    def simulate_process_exit(self):
        """The kernel drops every region lock of a process that exits or dies."""
        self._owner_fd.clear()


@pytest.fixture
def windows_lock(monkeypatch):
    import lib.server_boot.lock as lock
    fake = _FakeMsvcrt()
    monkeypatch.setattr(lock, '_IS_WINDOWS', True)
    monkeypatch.setitem(sys.modules, 'msvcrt', fake)
    return lock, fake


def _write_lock(path, pid, host='winhost'):
    with open(path, 'w') as f:
        f.write('%d@%s\n' % (pid, host))


def _dead_pid():
    pid = os.fork()
    if pid == 0:
        os._exit(0)
    os.waitpid(pid, 0)
    return pid


def test_windows_branch_selects_the_msvcrt_primitive(windows_lock):
    lock, fake = windows_lock
    adapter = lock._platform_lock_adapter()
    assert isinstance(adapter, lock._MsvcrtByteRangeLock)
    assert adapter.supports_stale_reclaim is False
    assert adapter._msvcrt is fake


def test_second_process_is_refused_while_the_first_holds(windows_lock, tmp_path):
    lock, fake = windows_lock
    path = str(tmp_path / '.server.lock')
    first_log = _Log()
    ok, fd = lock._acquire_instance_lock(path, first_log, hostname='winhost')
    assert ok is True and fd is not None
    try:
        second_log = _Log()
        ok2, fd2 = lock._acquire_instance_lock(path, second_log, hostname='winhost')
        assert (ok2, fd2) == (False, None)
        assert len(fake._owner_fd) == 1
        with open(path) as f:
            assert f.readline().strip() == '%d@winhost' % os.getpid()
    finally:
        fd.close()
        fake.simulate_process_exit()


def test_reacquire_in_the_same_process_is_refused_until_released(windows_lock, tmp_path):
    lock, fake = windows_lock
    path = str(tmp_path / '.server.lock')
    ok, fd = lock._acquire_instance_lock(path, _Log(), hostname='winhost')
    assert ok is True
    try:
        # A second open handle conflicts with the held region, like a second
        # process would; the lock is owned by the handle, not by the process.
        assert lock._acquire_instance_lock(path, _Log(), hostname='winhost') == (False, None)
    finally:
        fake.simulate_process_exit()
        fd.close()
    ok, fd = lock._acquire_instance_lock(path, _Log(), hostname='winhost')
    try:
        assert ok is True and fd is not None
    finally:
        fd.close()
        fake.simulate_process_exit()


def test_lock_of_an_abnormally_exited_process_is_recovered(windows_lock, tmp_path):
    lock, fake = windows_lock
    path = str(tmp_path / '.server.lock')
    ok, fd = lock._acquire_instance_lock(path, _Log(), hostname='winhost')
    assert ok is True
    # Abnormal exit: no unlock; the kernel releases the region, and the file
    # keeps the dead holder's stamp.
    fake.simulate_process_exit()
    fd.close()
    _write_lock(path, _dead_pid())

    log = _Log()
    ok, fd = lock._acquire_instance_lock(path, log, hostname='winhost')
    try:
        assert ok is True and fd is not None
        assert not log.has('critical', 'another instance')
        with open(path) as f:
            assert f.readline().strip() == '%d@winhost' % os.getpid()
    finally:
        fd.close()
        fake.simulate_process_exit()


def test_a_live_region_is_never_reclaimed_from_a_stale_stamp(windows_lock, tmp_path):
    """On Windows the OS lock is the authority: a dead-pid stamp does not free it."""
    lock, fake = windows_lock
    path = str(tmp_path / '.server.lock')
    dead = _dead_pid()
    keeper = open(path, 'w+')
    _write_lock(path, dead)
    fake.locking(keeper.fileno(), fake.LK_NBLCK, 1)
    log = _Log()
    try:
        assert lock._acquire_instance_lock(path, log, hostname='winhost') == (False, None)
        assert not log.has('warning', 'reclaiming stale lock')
        with open(path) as f:
            assert f.readline().strip() == '%d@winhost' % dead  # stamp untouched
    finally:
        fake.simulate_process_exit()
        keeper.close()


def test_missing_msvcrt_refuses_to_run_instead_of_skipping(monkeypatch, tmp_path):
    import lib.server_boot.lock as lock
    monkeypatch.setattr(lock, '_IS_WINDOWS', True)
    monkeypatch.setitem(sys.modules, 'msvcrt', None)  # ``import msvcrt`` -> ImportError
    log = _Log()
    result = lock._acquire_instance_lock(str(tmp_path / '.server.lock'), log, hostname='winhost')
    assert result == (False, None)
    assert log.has('critical', 'refusing to run without mutual exclusion')


def test_missing_fcntl_refuses_to_run_instead_of_skipping(monkeypatch, tmp_path):
    import lib.server_boot.lock as lock
    monkeypatch.setattr(lock, '_IS_WINDOWS', False)
    monkeypatch.setitem(sys.modules, 'fcntl', None)
    log = _Log()
    result = lock._acquire_instance_lock(str(tmp_path / '.server.lock'), log, hostname='host')
    assert result == (False, None)
    assert log.has('critical', 'refusing to run without mutual exclusion')


def test_unopenable_lock_path_refuses_instead_of_proceeding(tmp_path):
    import lib.server_boot.lock as lock
    log = _Log()
    result = lock._acquire_instance_lock(
        str(tmp_path / 'missing-dir' / '.server.lock'), log, hostname='host')
    assert result == (False, None)
    assert log.has('critical', 'refusing to run without an instance lock')


def test_windows_liveness_probe_never_signals_the_owner(monkeypatch):
    import lib.compat
    import lib.server_boot.lock as lock
    monkeypatch.setattr(lock, '_IS_WINDOWS', True)
    monkeypatch.setattr(lib.compat, 'is_process_alive', lambda pid: pid == 4242)
    monkeypatch.setattr(lock, '_pid_alive',
                        lambda pid: (_ for _ in ()).throw(AssertionError('os.kill must not run')))
    assert lock._pid_is_live_server(4242) is True
    assert lock._pid_is_live_server(99) is False
