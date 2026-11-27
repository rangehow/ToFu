"""Pre-lib synthetic-probe guard. Python-level defense, not an OS sandbox.

Loaded explicitly with python -S before site, candidate or third-party imports.
Only scratch is writable; scratch and Python dependency roots are readable.
Network syscalls and DNS exposed by Python are denied, including loopback.
"""
import os
import sys
import threading
import socket
import _socket

SCRATCH = os.path.realpath(os.environ['AUDIT_SCRATCH'])
DEPENDENCIES = tuple(os.path.realpath(p) for p in os.environ['AUDIT_DEPENDENCIES'].split(os.pathsep) if p)
ORIGINAL = {n: getattr(os, n) for n in ('stat', 'lstat', 'access', 'open', 'readlink')}
LOCAL = threading.local()
CONFIG_OPENS = []
DENIED = []
NETWORK_DENIAL_FRAMES = []


def _within(path, root):
    return path == root or path.startswith(root + os.sep)


def _deny(kind, value):
    DENIED.append((kind, str(value)))
    if kind.startswith('IP '):
        frames = []
        frame = sys._getframe(1)
        while frame is not None and len(frames) < 16:
            frames.append((os.path.basename(frame.f_code.co_filename), frame.f_code.co_name, frame.f_lineno))
            frame = frame.f_back
        NETWORK_DENIAL_FRAMES.append(frames)
    raise PermissionError('synthetic guard: ' + kind + ' denied')


def _permitted(path, write):
    # Device streams are not configuration or user data; UUID needs entropy.
    return (path == '/dev/null' or (path == '/dev/urandom' and not write)
            or _within(path, SCRATCH)
            or (not write and any(_within(path, d) for d in DEPENDENCIES)))


def _resolve_metadata_check(path):
    # realpath walks ancestors and may follow a symlink. Refuse an outside
    # target BEFORE even lstat/readlink of that target, while allowing metadata
    # of the ancestors needed to reach an explicitly permitted root.
    absolute = os.path.abspath(os.fsdecode(path))
    roots = (SCRATCH, *DEPENDENCIES, '/dev/null', '/dev/urandom')
    if not any(_within(absolute, root) or _within(root, absolute) or absolute == '/' for root in roots):
        _deny('outside resolution metadata', absolute)


def _path(path, *, write=False):
    if isinstance(path, int):
        _deny('file descriptor path', path)
    absolute = os.path.abspath(os.fsdecode(path))
    # Reject outside lexical paths before realpath can touch their metadata.
    if not _permitted(absolute, write):
        _deny('outside ' + ('write' if write else 'read'), absolute)
    try:
        LOCAL.checking = True
        resolved = os.path.realpath(absolute)
    finally:
        LOCAL.checking = False
    if not _permitted(resolved, write):
        _deny('outside ' + ('write' if write else 'read'), resolved)
    return resolved


def _stat(path, *args, **kwargs):
    if getattr(LOCAL, 'checking', False):
        _resolve_metadata_check(path)
        return ORIGINAL['stat'](path, *args, **kwargs)
    if kwargs.get('dir_fd') is not None:
        _deny('stat dir_fd', path)
    _path(path)
    return ORIGINAL['stat'](path, *args, **kwargs)


def _lstat(path, *args, **kwargs):
    if getattr(LOCAL, 'checking', False):
        _resolve_metadata_check(path)
        return ORIGINAL['lstat'](path, *args, **kwargs)
    if kwargs.get('dir_fd') is not None:
        _deny('lstat dir_fd', path)
    _path(path)
    return ORIGINAL['lstat'](path, *args, **kwargs)


def _access(path, *args, **kwargs):
    if kwargs.get('dir_fd') is not None:
        _deny('access dir_fd', path)
    _path(path)
    return ORIGINAL['access'](path, *args, **kwargs)


def _readlink(path, *args, **kwargs):
    if getattr(LOCAL, 'checking', False):
        _resolve_metadata_check(path)
        return ORIGINAL['readlink'](path, *args, **kwargs)
    if kwargs.get('dir_fd') is not None:
        _deny('readlink dir_fd', path)
    _path(path)
    return ORIGINAL['readlink'](path, *args, **kwargs)


def _open(path, flags, mode=0o777, *, dir_fd=None):
    if dir_fd is not None:
        _deny('open dir_fd', path)
    _path(path, write=bool(flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND)))
    return ORIGINAL['open'](path, flags, mode)


def _audit(event, args):
    if getattr(LOCAL, 'checking', False):
        return
    if event == 'open':
        path, mode, flags = args
        if isinstance(path, int):
            _deny('open file descriptor', path)
        write = (isinstance(mode, str) and any(c in mode for c in 'wax+')) or (
            isinstance(flags, int) and bool(flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND)))
        resolved = _path(path, write=write)
        if resolved in (os.path.join(SCRATCH, 'data/config/server_config.json'),
                        os.path.join(SCRATCH, 'data/config/features.json')) and not write:
            CONFIG_OPENS.append(os.path.basename(resolved))
    elif event in ('os.listdir', 'os.scandir'):
        _path(args[0] if args else '.')
    elif event in ('os.remove', 'os.rmdir', 'os.mkdir', 'os.chmod', 'os.chown', 'os.truncate', 'os.utime'):
        _path(args[0], write=True)
    elif event in ('os.rename', 'os.replace', 'os.link', 'os.symlink'):
        _path(args[0], write=True)
        _path(args[1], write=True)
    elif event in ('subprocess.Popen', 'os.system', 'os.exec', 'os.spawn', 'os.posix_spawn'):
        _deny('subprocess', event)
    elif event in ('socket.connect', 'socket.bind', 'socket.sendto', 'socket.sendmsg'):
        sock = args[0]
        family = sock.family
        if family in (socket.AF_INET, socket.AF_INET6):
            _deny('IP ' + event, family)
        if family == socket.AF_UNIX and len(args) > 1:
            address = args[-1]
            if isinstance(address, (str, bytes)) and address:
                _path(address)
    elif event.startswith('socket.get'):
        _deny('DNS ' + event, '')


def _dns(*args, **kwargs):
    _deny('DNS', '')


os.stat, os.lstat, os.access, os.open, os.readlink = _stat, _lstat, _access, _open, _readlink
sys.addaudithook(_audit)
for _name in ('getaddrinfo', 'gethostbyname', 'gethostbyname_ex', 'gethostbyaddr', 'getnameinfo', 'getfqdn'):
    if hasattr(socket, _name):
        setattr(socket, _name, _dns)
    if hasattr(_socket, _name):
        setattr(_socket, _name, _dns)
# -S avoids executing shared .pth files prior to the guard. Add dependencies,
# but never process their .pth files; candidate must precede dependencies.
for _dependency in DEPENDENCIES:
    if _dependency not in sys.path:
        sys.path.append(_dependency)
READY = True
