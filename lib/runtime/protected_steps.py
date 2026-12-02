"""Protected steps: process-lifetime markers that a server restart must not interrupt."""
from __future__ import annotations

from contextlib import contextmanager
import os
import socket

from lib.runtime._rust_bridge import call as _rust_call

_KINDS = frozenset({'git_land', 'export'})
_PRECEDENCE_LOCK, _LANDING_LOCK, _PENDING_RESTART = (
    'restart-precedence.lock', 'landing.lock', 'restart-pending.json')
_retained: 'RestartPrecedence | None' = None


def _ps(op: str, **kw):
    return _rust_call(f'runtime.protected_steps.{op}', kw)


def protected_steps_root() -> str:
    from lib.runtime.runtime_paths import data_root
    return os.path.join(data_root(), 'protected-steps')


def _locks_root() -> str:
    root = protected_steps_root() + '-locks'
    os.makedirs(root, exist_ok=True)
    return root


def _open_lock(name: str) -> int:
    return os.open(os.path.join(_locks_root(), name), os.O_CREAT | os.O_RDWR | os.O_CLOEXEC, 0o600)


def _flock(fd: int, mode: int, on_wait=None) -> None:
    import fcntl
    try:
        fcntl.flock(fd, mode | fcntl.LOCK_NB)
    except BlockingIOError:
        if on_wait is not None:
            on_wait()
        fcntl.flock(fd, mode)


def _retained_here() -> 'RestartPrecedence | None':
    return _retained if _retained is not None and _retained.root == _locks_root() else None


def pending_restart() -> dict | None:
    import fcntl
    root = protected_steps_root() + '-locks'
    if _retained_here() is not None:
        return _retained.info
    try:
        fd = os.open(os.path.join(root, _PRECEDENCE_LOCK), os.O_RDONLY | os.O_CLOEXEC)
    except FileNotFoundError:
        return None
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return _ps('read_pending_restart', info_path=os.path.join(root, _PENDING_RESTART))
        return None
    finally:
        os.close(fd)


class RestartPrecedence:
    """Held by one restart: new protected steps wait until ``release`` or process exit."""

    def __init__(self, fds: list[int], info_path: str) -> None:
        self._fds, self._info_path, self.retained, self.info = fds, info_path, False, {}
        self.root = os.path.dirname(info_path)

    def retain_until_exit(self) -> None:
        global _retained
        self.retained, _retained = True, self

    def abandon(self) -> None:
        global _retained
        if _retained is self:
            _retained = None
        self.retained = False
        self.release()

    def release(self) -> None:
        if self.retained:
            return
        _ps('remove_marker', path=self._info_path)
        while self._fds:
            os.close(self._fds.pop())


@contextmanager
def restart_precedence(detail: str, *, on_wait=None):
    if _retained_here() is not None:
        yield _retained
        return
    fds = [_open_lock(_PRECEDENCE_LOCK)]
    holder = RestartPrecedence(fds, os.path.join(_locks_root(), _PENDING_RESTART))
    try:
        import fcntl
        _flock(fds[0], fcntl.LOCK_EX, on_wait and (lambda: on_wait(_ps('format_wait_messages', mode='other_restart')['message'])))
        holder.info = _ps('write_pending_restart', info_path=holder._info_path,
                          host=socket.gethostname(), pid=os.getpid(), detail=str(detail))
        fds.append(_open_lock(_LANDING_LOCK))
        _flock(fds[1], fcntl.LOCK_EX, on_wait and (lambda: on_wait(
            _ps('format_wait_messages', mode='restart_precedence',
                root=protected_steps_root(), host=socket.gethostname())['message'])))
        yield holder
    finally:
        holder.release()


@contextmanager
def protected_step(kind: str, *, detail: str = '', on_wait=None):
    if kind not in _KINDS:
        raise ValueError(f'unknown protected step: {kind!r}')
    import fcntl
    if _retained_here() is not None:
        raise RuntimeError(f'this process handed over a restart ({_retained.info.get("detail")}); '
                           f'a {kind} cannot start before it is replaced')
    root = protected_steps_root()
    os.makedirs(root, exist_ok=True)
    landing_fd = _open_lock(_LANDING_LOCK)
    try:
        precedence_fd = _open_lock(_PRECEDENCE_LOCK)
        try:
            _flock(precedence_fd, fcntl.LOCK_SH, on_wait and (lambda: on_wait(
                _ps('format_wait_messages', mode='protected_step', kind=kind,
                    pending=pending_restart() or {})['message'])))
            _flock(landing_fd, fcntl.LOCK_SH)
        finally:
            os.close(precedence_fd)
        created = _ps('create_marker', root=root, kind=kind, detail=str(detail),
                      host=socket.gethostname(), pid=os.getpid())
        try:
            yield created['marker']
        finally:
            _ps('remove_marker', path=created['path'])
    finally:
        os.close(landing_fd)


def active_protected_steps() -> list[dict]:
    return list(_ps('active_steps', root=protected_steps_root(), host=socket.gethostname()))


__all__ = ['RestartPrecedence', 'active_protected_steps', 'pending_restart', 'protected_step',
           'protected_steps_root', 'restart_precedence']
