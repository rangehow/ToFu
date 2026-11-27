"""Pre-application Python guard for this synthetic audit; not an OS sandbox.

The launcher uses python -S and imports this module explicitly before loading
any checkout code (avoids third-party .pth files running before sitecustomize).
All paths are canonicalized. Only scratch and the named interpreter dependency
roots may be read; only scratch may be written. Native-library syscalls are not
intercepted: this guard is defense in depth, not a security boundary.
"""
import os
import socket
import sys
import threading

SCRATCH = os.path.realpath(os.environ['AUDIT_SCRATCH'])
DEPENDENCIES = tuple(os.path.realpath(p) for p in os.environ['AUDIT_DEPENDENCIES'].split(os.pathsep))
SYNTHETIC_READS = set()
DENIALS = []
_tls = threading.local()
_original = {name: getattr(os, name) for name in ('stat', 'lstat', 'access', 'readlink', 'open')}


def _canonical(path):
    if isinstance(path, int):
        return None  # Already-open descriptor; launcher inherits only standard streams.
    value = os.fsdecode(path)
    _tls.resolving = True
    try:
        return os.path.realpath(os.path.abspath(value))
    finally:
        _tls.resolving = False


def _within(path, root):
    return path == root or path.startswith(root + os.sep)


def _check(path, *, write=False):
    if isinstance(path, int):
        return
    allowed = (SCRATCH,) if write else (SCRATCH,) + DEPENDENCIES
    absolute = os.path.abspath(os.fsdecode(path))
    # Deny lexical escapes before realpath can lstat their ancestors or target.
    if not any(_within(absolute, root) for root in allowed):
        DENIALS.append(('write' if write else 'read', absolute))
        raise PermissionError('audit guard refused path outside allowlist')
    resolved = _canonical(absolute)
    if not any(_within(resolved, root) for root in allowed):
        DENIALS.append(('write' if write else 'read', resolved))
        raise PermissionError('audit guard refused resolved path outside allowlist')


def _check_resolution_metadata(path):
    absolute = os.path.abspath(os.fsdecode(path))
    # Entropy is read-enabled only by the candidate pytest bootstrap.
    roots = (SCRATCH, '/dev/urandom') + DEPENDENCIES
    if not any(_within(absolute, root) or _within(root, absolute) or absolute == '/' for root in roots):
        DENIALS.append(('resolution metadata', absolute))
        raise PermissionError('audit guard refused outside resolution metadata')


def _wrap_path(name):
    original = _original[name]
    def wrapper(path, *args, **kwargs):
        if getattr(_tls, 'resolving', False):
            _check_resolution_metadata(path)
            return original(path, *args, **kwargs)
        if kwargs.get('dir_fd') is not None:
            raise PermissionError('audit guard refuses dir_fd path operations')
        _check(path)
        return original(path, *args, **kwargs)
    return wrapper


for _name in ('stat', 'lstat', 'access', 'readlink'):
    setattr(os, _name, _wrap_path(_name))


def _guarded_os_open(path, flags, mode=0o777, *, dir_fd=None):
    if dir_fd is not None:
        raise PermissionError('audit guard refuses dir_fd opens')
    writes = flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND)
    _check(path, write=bool(writes))
    return _original['open'](path, flags, mode)


os.open = _guarded_os_open


def _audit(event, args):
    if event == 'open':
        path, _mode, flags = args
        writes = flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND)
        _check(path, write=bool(writes))
        resolved = _canonical(path)
        for basename in ('server_config.json', 'features.json'):
            if resolved == os.path.join(SCRATCH, 'data', 'config', basename):
                SYNTHETIC_READS.add(basename)
    elif event in ('os.listdir', 'os.scandir', 'os.chdir'):
        _check(args[0] if args else '.')
    elif event in ('os.remove', 'os.rmdir', 'os.mkdir', 'os.chmod', 'os.chown', 'os.utime', 'os.truncate'):
        _check(args[0], write=True)
    elif event in ('os.rename', 'os.link', 'os.symlink'):
        _check(args[0], write=True)
        _check(args[1], write=True)
    elif event in ('socket.connect', 'socket.bind', 'socket.getaddrinfo', 'socket.gethostbyname', 'socket.gethostbyaddr', 'socket.getnameinfo'):
        raise PermissionError('audit guard prohibits network and DNS')
    elif event in ('subprocess.Popen', 'os.system', 'os.exec', 'os.spawn'):
        raise PermissionError('audit guard prohibits child processes')


sys.addaudithook(_audit)


def _blocked(*_args, **_kwargs):
    raise PermissionError('audit guard prohibits network and DNS')


# Block connect/bind even for loopback and Unix sockets, plus UDP send paths.
for _name in ('connect', 'connect_ex', 'bind', 'send', 'sendall', 'sendto', 'sendmsg'):
    if hasattr(socket.socket, _name):
        setattr(socket.socket, _name, _blocked)
for _name in ('getaddrinfo', 'gethostbyname', 'gethostbyname_ex', 'gethostbyaddr', 'getnameinfo'):
    setattr(socket, _name, _blocked)

GUARD_ACTIVE = True
