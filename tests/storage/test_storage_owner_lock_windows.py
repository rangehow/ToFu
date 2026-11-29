"""A Windows sidecar may start beside its own Web parent's mandatory lock.

Executable specification for ``ProjectLease._assert_windows_server_owner``.

On Windows ``msvcrt.locking`` installs a MANDATORY byte-range lock, so the
first byte of ``.server.lock`` cannot be read while the Web owner holds it: the
frozen desktop server reached phase 3 and died with
``PermissionError: [Errno 13]`` from ``readline``. The owner check must take the
same evidence POSIX takes with ``flock`` — a region it cannot lock names a live
owner — and accept only the parent that spawned this sidecar.
"""
from __future__ import annotations

import sys
import types
from pathlib import Path

import pytest

from lib.storage.errors import StorageError
from lib.storage_authority_sql import preflight


pytestmark = pytest.mark.unit


class _FakeMsvcrt(types.SimpleNamespace):
    """Byte-range locking with real Windows semantics: held or free."""

    LK_NBLCK = 2
    LK_UNLCK = 0

    def __init__(self, held: bool) -> None:
        super().__init__()
        self.held = held
        self.calls: list[tuple[int, int]] = []

    def locking(self, fd, mode, length):
        self.calls.append((mode, length))
        if mode == self.LK_NBLCK and self.held:
            # ERROR_LOCK_VIOLATION, exactly what Windows reports.
            raise PermissionError(13, 'Permission denied')


class _FakePsutil(types.SimpleNamespace):
    def __init__(self, alive: set[int]) -> None:
        super().__init__(pid_exists=lambda pid: pid in alive)


@pytest.fixture
def lease(tmp_path, monkeypatch):
    data = tmp_path / 'data'
    data.mkdir()
    (data / '.server.lock').write_text('999999@elsewhere\n', encoding='utf-8')

    def build(parent: int | None, held: bool, alive: set[int]):
        fake = _FakeMsvcrt(held)
        monkeypatch.setitem(sys.modules, 'msvcrt', fake)
        monkeypatch.setitem(sys.modules, 'psutil', _FakePsutil(alive))
        instance = preflight.ProjectLease(data, expected_parent_pid=parent)
        instance.fake_msvcrt = fake
        return instance

    return build


def test_a_lock_held_by_the_live_parent_admits_the_sidecar(lease):
    """The stamp must not be read: its foreign pid would otherwise refuse."""
    lease(parent=4242, held=True, alive={4242})._assert_windows_server_owner()


def test_a_lock_held_by_something_else_still_refuses(lease):
    with pytest.raises(StorageError, match='still owns project storage'):
        lease(parent=4242, held=True, alive=set())._assert_windows_server_owner()
    with pytest.raises(StorageError, match='still owns project storage'):
        lease(parent=None, held=True, alive={4242})._assert_windows_server_owner()


def test_a_stale_stamp_is_reclaimable_and_released(lease):
    instance = lease(parent=4242, held=False, alive={4242})
    instance._assert_windows_server_owner()
    assert instance.fake_msvcrt.calls == [(_FakeMsvcrt.LK_NBLCK, 1), (_FakeMsvcrt.LK_UNLCK, 1)]


def test_acquire_routes_windows_through_the_lock_probe(lease, monkeypatch):
    """Regression: the Windows path never reads the unreadable stamp."""
    monkeypatch.setattr(preflight, '_IS_WINDOWS', True)

    def unreadable(*_args, **_kwargs):
        raise AssertionError('the owner stamp must not be read on Windows')

    monkeypatch.setattr(Path, 'read_text', unreadable)
    instance = lease(parent=4242, held=True, alive={4242})
    monkeypatch.setattr(preflight.ProjectLease, '_write_stamp',
                        lambda self, stamp: None)
    monkeypatch.setattr(Path, 'touch', lambda self, **kw: None)
    instance._assert_server_owner_is_parent()
