"""Assessment-only pre-import guard. Not a general OS sandbox.

Loaded by Python site initialization from the launcher-controlled PYTHONPATH,
before pytest, server, lib, or Sidecar imports. The launcher uses env -i and
owns the disposable root. Python-side socket audit allows only a loopback port
that a guarded child successfully bound; filesystem checks keep runtime data
inside scratch. Native code is not confined by Python hooks: the launcher also
traces network syscalls and reports that limitation.
"""
from __future__ import annotations

import builtins
import errno
import os
import socket
import sys
import threading

_ROOT = os.path.realpath(os.environ['OWNER_EVAL_ROOT'])
_REPO = os.path.realpath(os.environ['OWNER_EVAL_REPO'])
_PACKAGES = os.path.realpath(os.environ['OWNER_EVAL_PACKAGES'])
_VENV = os.path.dirname(os.path.dirname(os.path.dirname(_PACKAGES)))
_BASE = os.path.realpath(sys.base_prefix)
_CANARY = os.path.realpath(os.environ['OWNER_EVAL_CANARY'])
_REGISTRY = os.path.join(_ROOT, 'owned-loopback-ports')
_EVENTS = os.path.join(_ROOT, 'guard-events.jsonl')
_ACTIVE = False
_LOCAL = threading.local()
_STAT = os.stat
_LSTAT = os.lstat
_ACCESS = os.access
_BIND = socket.socket.bind
_GETADDRINFO = socket.getaddrinfo
_OPEN = builtins.open

if not (os.path.isabs(_ROOT) and os.path.isdir(_ROOT) and os.path.isdir(_REPO)
        and os.path.isdir(_PACKAGES) and not _CANARY.startswith(_ROOT + os.sep)):
    os._exit(91)
_FD = os.open(_EVENTS, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)


def _event(kind):
    # No paths, headers, tokens or payloads are recorded here.
    os.write(_FD, ('{"pid":%d,"event":"%s"}\n' % (os.getpid(), kind)).encode())


def _inside(path, root):
    return path == root or path.startswith(root + os.sep)


def _resolve(path):
    if isinstance(path, int):
        return None
    try:
        value = os.fsdecode(os.fspath(path))
    except (TypeError, ValueError):
        return None
    if getattr(_LOCAL, 'resolving', False):
        return None
    _LOCAL.resolving = True
    try:
        return os.path.realpath(value)
    finally:
        _LOCAL.resolving = False


def _permitted_path(path):
    path = _resolve(path)
    if path is None:
        return True
    if _inside(path, _ROOT):
        return True
    if path == _CANARY or _inside(path, os.path.dirname(_CANARY)):
        return False
    if os.path.basename(path) in {'.env', 'server_config.json', 'features.json',
                                 'auth.json', 'credentials.json'}:
        return False
    # Installed distribution RECORD entries may stat scripts under the
    # shared venv's bin/ as well as site-packages; this is package metadata,
    # not permission to read runtime/config content.
    if _inside(path, _VENV) or _inside(path, _BASE):
        return True
    if _inside(path, _REPO):
        relative = os.path.relpath(path, _REPO).split(os.sep)
        if relative[0] in {'data', 'logs', 'uploads', 'output', '.tofu'}:
            return False
        return relative[-1] not in {'.env', 'server_config.json', 'features.json',
                                    'auth.json', 'credentials.json'}
    # Only system dependencies / kernel metadata and /dev/null are allowed
    # outside the checkout, interpreter, packages and scratch.
    return (any(_inside(path, root) for root in ('/usr', '/lib', '/lib64', '/proc', '/sys', '/etc'))
            or path in {'/dev/null', '/dev/urandom', '/dev/random'})


def _check_path(path, *, metadata=False):
    resolved = _resolve(path)
    # The real app's dotenv loader asks whether <checkout>/.env exists.
    # Present a synthetic absent file without touching the real one; pytest
    # and the report record this safety substitution explicitly.
    if (metadata and resolved == os.path.join(_REPO, '.env')):
        _event('synthetic_absent_dotenv')
        raise FileNotFoundError(errno.ENOENT, 'assessment uses no checkout dotenv')
    if _permitted_path(path):
        return
    # Path.resolve(strict=True) walks lstat over parents of permitted roots.
    # Metadata on those directories grants neither listing nor reading them.
    if metadata and resolved and any(_inside(root, resolved) for root in (_ROOT, _REPO, _VENV, _BASE)):
        return
    if metadata and resolved in {os.path.join(_REPO, name)
                                 for name in ('data', 'logs', 'uploads', 'output', '.tofu')}:
        return  # pytest may classify the directory itself, never its contents
    category = ('checkout' if resolved and _inside(resolved, _REPO)
                else 'scratch_parent' if resolved and _inside(_ROOT, resolved)
                else 'temporary' if resolved and _inside(resolved, '/tmp')
                else 'user_tree' if resolved and _inside(resolved, '/mnt/rangehow')
                else 'other')
    _event('denied_path_' + category)
    raise PermissionError(errno.EACCES, 'assessment isolation forbids path category=' + category)


def _stat(path, *args, **kwargs):
    _check_path(path, metadata=True)
    return _STAT(path, *args, **kwargs)


def _lstat(path, *args, **kwargs):
    _check_path(path, metadata=True)
    return _LSTAT(path, *args, **kwargs)


def _access(path, *args, **kwargs):
    _check_path(path, metadata=True)
    return _ACCESS(path, *args, **kwargs)


def _port_owned(port):
    try:
        with _OPEN(_REGISTRY, 'r', encoding='ascii') as stream:
            return str(port) in stream.read().splitlines()
    except FileNotFoundError:
        return False


def _audit(event, args):
    if event == 'open':
        _check_path(args[0])
    elif event in {'os.listdir', 'os.scandir'} and args:
        _check_path(args[0])
    elif event in {'socket.connect', 'socket.bind', 'socket.sendto'}:
        sock, address = args[0], args[-1]
        family = sock.family
        if family == socket.AF_INET:
            allowed = (isinstance(address, tuple) and len(address) >= 2
                       and address[0] == '127.0.0.1'
                       and ((event == 'socket.bind' and address[1] == 0)
                            or (event == 'socket.connect' and _port_owned(address[1]))))
        elif family == socket.AF_UNIX:
            # Abstract bind is used by the Sidecar's PID-scoped reporter lease;
            # abstract connects are forbidden. Pathname sockets must be scratch.
            abstract = isinstance(address, (str, bytes)) and address[:1] in ('\0', b'\0')
            allowed = (event == 'socket.bind' if abstract else _inside(_resolve(address) or '', _ROOT))
        else:
            allowed = False
        if not allowed:
            _event('denied_network')
            raise PermissionError(errno.EPERM, 'assessment isolation forbids network target')


def _bind(sock, address):
    result = _BIND(sock, address)
    if sock.family == socket.AF_INET:
        port = sock.getsockname()[1]
        # The successful ephemeral loopback bind publishes its port to the
        # parent/client; no non-owned port is allowed by the pre-bind audit.
        fd = os.open(_REGISTRY, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        try:
            os.write(fd, ('%d\n' % port).encode('ascii'))
        finally:
            os.close(fd)
    return result


def _getaddrinfo(host, port, family=0, type=0, proto=0, flags=0):
    if host not in ('127.0.0.1', 'localhost', None):
        _event('denied_dns')
        raise PermissionError(errno.EPERM, 'assessment isolation forbids DNS')
    if host in ('127.0.0.1', 'localhost'):
        host = '127.0.0.1'
        flags |= socket.AI_NUMERICHOST
    return _GETADDRINFO(host, port, family, type, proto, flags)


os.stat = _stat
os.lstat = _lstat
os.access = _access
socket.socket.bind = _bind
socket.getaddrinfo = _getaddrinfo
sys.addaudithook(_audit)
# The real SQL Sidecar normally forces its SQLite temp files to a host-wide
# temporary_root. Keep that path in our owned scratch in every guarded Python
# child. This is a test-only path substitution, not a product optimization.
from serverctl_pkg import local_placement


def _scratch_temporary_root():
    return os.path.join(_ROOT, 'tmp')


local_placement.temporary_root = _scratch_temporary_root
local_placement.pin_temporary_directory = lambda environ=None: None
_ACTIVE = True
_event('guard_started')


def assert_active():
    if not (_ACTIVE and os.stat is _stat and socket.socket.bind is _bind
            and socket.getaddrinfo is _getaddrinfo
            and local_placement.temporary_root is _scratch_temporary_root):
        raise RuntimeError('assessment pre-import guard is not active')
    return {'preimport_guard': True, 'root': _ROOT, 'repo': _REPO,
            'network': 'Python audit: owned IPv4 loopback bind/connect only; native code not confined'}


def self_test():
    assert_active()
    for operation in (lambda: _OPEN(_CANARY, 'rb'), lambda: os.stat(_CANARY)):
        try:
            operation()
        except PermissionError:
            pass
        else:
            raise RuntimeError('outside synthetic canary was not refused')
    # This does not send a packet: audit rejects before connect syscall.
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        try:
            probe.connect(('192.0.2.1', 9))
        except PermissionError:
            pass
        else:
            raise RuntimeError('external-address probe was not refused')
    finally:
        probe.close()
    _event('self_test_passed')
