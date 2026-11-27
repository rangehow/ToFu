"""Task-local pre-import isolation guard for synthetic coordinator tests."""
import builtins
import errno
import fcntl
import io
import os
import socket
import sys
import tempfile
import threading

ROOT = os.path.abspath(os.environ['ISOLATION_ROOT'])
CHECKOUT = os.path.abspath(os.environ['ISOLATION_CHECKOUT'])
BASELINE = os.path.join(ROOT, 'baseline')
PROJECT_ROOT = '/mnt/rangehow/github-recovery-2026-11/ToFu'
PROTECTED = tuple(os.path.join(PROJECT_ROOT, item) for item in ('data', 'logs', 'output', 'uploads'))
WORKTREE_STATE = tuple(os.path.join(CHECKOUT, item) for item in ('data', 'logs', 'output', 'uploads', '.tofu'))
SENSITIVE = {'server_config.json', 'features.json', '.env', 'credentials.json'}
REGISTRY = os.path.join(ROOT, 'loopback-registry')
_original_lstat = os.lstat
_original_realpath = os.path.realpath


def _inside(path, root):
    return path == root or path.startswith(root + os.sep)


def _check_path(value):
    if isinstance(value, int) or value is None:
        return
    try:
        path = os.path.abspath(os.fsdecode(value))
    except (TypeError, ValueError):
        return
    # Resolve symlinks through the original lstat, not our checked wrapper.
    # The guard never reads contents to resolve a path.
    resolved = _safe_realpath(path)
    if os.path.basename(path) in SENSITIVE and not _inside(resolved, ROOT):
        raise PermissionError('synthetic guard blocked an external config path')
    if any(_inside(path, root) or _inside(resolved, root) for root in WORKTREE_STATE):
        os.write(2, ('synthetic guard blocked worktree-state path=' + path + '\n').encode())
        raise PermissionError('synthetic guard blocked worktree state')
    allowed = any(_inside(path, root) and _inside(resolved, root) for root in (ROOT, CHECKOUT))
    baseline_venv = os.path.join(BASELINE, '.venv')
    checkout_venv = os.path.join(CHECKOUT, '.venv')
    if allowed or (_inside(path, baseline_venv) and _inside(resolved, checkout_venv)):
        return
    if any(_inside(path, root) or _inside(resolved, root) for root in PROTECTED):
        os.write(2, ('synthetic guard blocked path=' + path + '\n').encode())
        raise PermissionError('synthetic guard blocked an external state path')


def _at(path, dir_fd=None):
    if isinstance(path, int) or path is None or dir_fd is None or dir_fd < 0:
        return path
    text = os.fsdecode(path)
    if os.path.isabs(text):
        return text
    return os.path.join(os.readlink(f'/proc/self/fd/{dir_fd}'), text)


def _audit(event, args):
    if event == 'subprocess.Popen':
        executable, arguments, _, supplied = args
        name = os.path.basename(os.fsdecode(executable))
        argv = list(arguments) if isinstance(arguments, (tuple, list)) else []
        if name.startswith('python'):
            child_env = os.environ if supplied is None else supplied
            guard = os.path.join(ROOT, 'guard')
            if (any(flag in argv for flag in ('-I', '-E', '-S'))
                    or child_env.get('ISOLATION_ROOT') != ROOT
                    or child_env.get('ISOLATION_CHECKOUT') != CHECKOUT
                    or child_env.get('PYTHONPATH', '').split(os.pathsep)[0] != guard
                    or not _inside(os.path.abspath(child_env.get('HOME', '/')), ROOT)
                    or not _inside(os.path.abspath(child_env.get('TOFU_DATA_DIR', '/')), ROOT)
                    or (child_env.get('TOFU_PROJECT_PATH') and not _inside(
                        os.path.abspath(child_env['TOFU_PROJECT_PATH']), ROOT))
                    or (child_env.get('TOFU_STORAGE_PROJECT_ROOT') and not _inside(
                        os.path.abspath(child_env['TOFU_STORAGE_PROJECT_ROOT']), ROOT))):
                raise PermissionError('synthetic guard blocked unguarded Python child')
        elif name == 'git':
            if not any(command in argv for command in ('show', 'rev-parse', 'status', 'diff', 'log')):
                raise PermissionError('synthetic guard blocked non-read-only Git child')
            if any(option in argv for option in ('-c', '--config-env', '-C')):
                raise PermissionError('synthetic guard blocked Git path/config override')
        else:
            raise PermissionError('synthetic guard blocked unguarded executable')
    if event in ('os.system', 'os.exec'):
        raise PermissionError('synthetic guard blocked shell/exec')
    if event == 'open' and getattr(_local, 'checked_open', False):
        return
    if event in ('open', 'os.listdir', 'os.scandir'):
        _check_path(args[0])
    elif event in ('os.remove', 'os.rmdir'):
        _check_path(_at(args[0], args[1]))
    elif event in ('os.mkdir', 'os.chmod'):
        _check_path(_at(args[0], args[2]))
    elif event in ('os.rename', 'os.replace', 'os.link'):
        _check_path(_at(args[0], args[2])); _check_path(_at(args[1], args[3]))
    elif event == 'os.symlink':
        _check_path(args[0]); _check_path(_at(args[1], args[2]))

sys.addaudithook(_audit)


def _wrap_path(fn):
    def checked(path, *args, **kwargs):
        _check_path(_at(path, kwargs.get('dir_fd')))
        return fn(path, *args, **kwargs)
    return checked

# realpath's implementation uses lstat, so resolve through the saved primitive
# while inspecting other calls; nested resolutions bypass only this wrapper.
_local = threading.local()

def _safe_realpath(path, *args, **kwargs):
    previous = getattr(_local, 'resolving', False)
    _local.resolving = True
    try:
        return _original_realpath(path, *args, **kwargs)
    finally:
        _local.resolving = previous

_original_realpath = os.path.realpath
os.path.realpath = _safe_realpath
_old_check_path = _check_path

def _check_path(value):
    if getattr(_local, 'resolving', False):
        return
    return _old_check_path(value)

_original_stat = os.stat

def _checked_stat(path, *args, **kwargs):
    try:
        ancestor = os.path.abspath(os.fsdecode(_at(path, kwargs.get('dir_fd'))))
    except (TypeError, ValueError):
        ancestor = None
    # Hide worktree state from metadata probes without accessing it. Runtime
    # opens/listings still fail closed through the audit hook.
    if ancestor is not None and any(_inside(ancestor, root) for root in WORKTREE_STATE):
        raise FileNotFoundError(errno.ENOENT, 'synthetic guard hides worktree state', ancestor)
    # pytest probes whether ancestors of its own checkout are directories;
    # admit metadata for those exact ancestors, never their contents.
    if ancestor is not None and _inside(CHECKOUT, ancestor):
        return _original_stat(path, *args, **kwargs)
    _check_path(_at(path, kwargs.get('dir_fd')))
    return _original_stat(path, *args, **kwargs)

_original_open = os.open

def _checked_open(path, *args, **kwargs):
    _check_path(_at(path, kwargs.get('dir_fd')))
    previous = getattr(_local, 'checked_open', False)
    _local.checked_open = True
    try:
        return _original_open(path, *args, **kwargs)
    finally:
        _local.checked_open = previous

os.stat = _checked_stat
os.lstat = _wrap_path(os.lstat)
os.access = _wrap_path(os.access)
os.open = _checked_open

_original_bind = socket.socket.bind
_original_connect = socket.socket.connect
_original_connect_ex = socket.socket.connect_ex
_original_sendto = socket.socket.sendto
_original_getaddrinfo = socket.getaddrinfo


def _register(sock):
    pid, fd = os.getpid(), sock.fileno()
    port = sock.getsockname()[1]
    inode = os.readlink(f'/proc/{pid}/fd/{fd}')
    with builtins.open(REGISTRY, 'a+', encoding='ascii') as registry:
        fcntl.flock(registry, fcntl.LOCK_EX)
        registry.write(f'{pid} {fd} {port} {inode}\n')
        registry.flush()
        fcntl.flock(registry, fcntl.LOCK_UN)


def _allowed_address(address):
    if not isinstance(address, tuple) or len(address) < 2 or address[0] != '127.0.0.1':
        return False
    try:
        with builtins.open(REGISTRY, encoding='ascii') as registry:
            fcntl.flock(registry, fcntl.LOCK_SH)
            lines = list(registry)
            fcntl.flock(registry, fcntl.LOCK_UN)
    except FileNotFoundError:
        return False
    for line in lines:
        try:
            pid, fd, port, inode = line.split()
            if int(port) == address[1] and os.readlink(f'/proc/{pid}/fd/{fd}') == inode:
                return True
        except (OSError, ValueError):
            continue
    return False


def _bind(sock, address):
    if sock.family in (socket.AF_INET, socket.AF_INET6):
        if (sock.family != socket.AF_INET or not isinstance(address, tuple)
                or address[0] != '127.0.0.1' or address[1] != 0
                or (sock.type & 15) != socket.SOCK_STREAM):
            raise PermissionError('synthetic guard permits only owned ephemeral loopback listeners')
        result = _original_bind(sock, address)
        _register(sock)
        return result
    return _original_bind(sock, address)


def _connect(sock, address):
    if sock.family in (socket.AF_INET, socket.AF_INET6) and not _allowed_address(address):
        raise PermissionError('synthetic guard blocked unowned network connection')
    return _original_connect(sock, address)


def _connect_ex(sock, address):
    if sock.family in (socket.AF_INET, socket.AF_INET6) and not _allowed_address(address):
        raise PermissionError('synthetic guard blocked unowned network connection')
    return _original_connect_ex(sock, address)


def _sendto(sock, *args):
    if sock.family in (socket.AF_INET, socket.AF_INET6):
        raise PermissionError('synthetic guard blocked datagram networking')
    return _original_sendto(sock, *args)


def _getaddrinfo(host, *args, **kwargs):
    if host not in ('127.0.0.1', None):
        raise PermissionError('synthetic guard blocked DNS')
    return _original_getaddrinfo(host, *args, **kwargs)

socket.socket.bind = _bind
socket.socket.connect = _connect
socket.socket.connect_ex = _connect_ex
socket.socket.sendto = _sendto
socket.getaddrinfo = _getaddrinfo

# Prevent pytest's host scratch preference from escaping this task's scratch.
os.environ['TMPDIR'] = os.path.join(ROOT, 'tmp')
tempfile.tempdir = os.environ['TMPDIR']
import serverctl_pkg.local_placement as _placement
_placement.pin_temporary_directory = lambda environ=None: os.environ['TMPDIR']

# An imported server may ask to load the checkout .env. The isolated tests
# provide their entire environment explicitly, so do not inspect that file.
import tofu_dotenv as _dotenv
_dotenv.load_dotenv_file = lambda path, environ=None: {}
