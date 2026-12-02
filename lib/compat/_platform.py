"""lib/compat/_platform.py — Cross-platform OS shims (pure logic in `tofu-core-utils`)."""

from __future__ import annotations

import getpass
import os
import sys
import tempfile

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger
from runtime_path_policy import get_runtime_base

logger = get_logger(__name__)

IS_WINDOWS = (os.name == 'nt')
IS_MACOS = (sys.platform == 'darwin')
IS_LINUX = (sys.platform.startswith('linux'))
HAS_PROCFS = IS_LINUX and os.path.isdir('/proc')
WINDOWS_COMMAND_LINE_LIMIT = 32767


def get_shell_args(command: str) -> list:
    """Return the argv list to execute *command* via the platform's shell."""
    return _bridge.call('cmp_get_shell_args', {'command': command, 'is_windows': bool(IS_WINDOWS)})


def windows_powershell_executable() -> str:
    """PowerShell 7 when installed, else the Windows PowerShell every Windows has."""
    import shutil
    found = shutil.which('pwsh') or shutil.which('powershell')
    if found:
        return found
    root = os.environ.get('SystemRoot') or r'C:\Windows'
    return os.path.join(root, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe')


def powershell_args(command: str, executable: str | None = None) -> list:
    """Return the argv that runs *command* as a non-interactive PowerShell script."""
    exe = executable or windows_powershell_executable()
    return _bridge.call('cmp_powershell_args', {'command': command, 'executable': exe})


def get_command_shell_args(command: str) -> list:
    """Return the argv for a model-authored ``run_command`` script."""
    return powershell_args(command) if IS_WINDOWS else get_shell_args(command)


def get_username(fallback: str = 'postgres') -> str:
    """Get the current OS username, cross-platform."""
    try:
        return getpass.getuser()
    except Exception as e:
        logger.debug('[compat] getpass.getuser failed: %s', e)
        return fallback


def get_temp_dir() -> str:
    """Return ``data/tmp/`` in the runtime data root, falling back to system temp."""
    _project_tmp = os.path.join(get_runtime_base(), 'data', 'tmp')
    try:
        os.makedirs(_project_tmp, exist_ok=True)
        return _project_tmp
    except OSError as e:
        logger.debug('[_platform] get_temp_dir caught %s: %s', type(e).__name__, e)
        return tempfile.gettempdir()


def is_process_alive(pid: int) -> bool:
    """Check if a process with the given PID exists, cross-platform."""
    if IS_WINDOWS:
        try:
            import ctypes
            kernel32 = ctypes.windll.kernel32
            handle = kernel32.OpenProcess(0x1000, False, pid)
            if handle:
                kernel32.CloseHandle(handle)
                return True
            return False
        except Exception as e:
            logger.debug('[compat] is_process_alive(%d) ctypes failed: %s', pid, e)
            return False
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError as e:
        logger.debug('[_platform] is_process_alive caught %s: %s', type(e).__name__, e)
        return False
    except PermissionError as e:
        logger.debug('[_platform] is_process_alive caught %s: %s', type(e).__name__, e)
        return True


def is_process_named(pid: int, name_substring: str) -> bool:
    """Check if a running process's command name contains *name_substring*."""
    import subprocess
    argv = _bridge.call('cmp_process_name_argv', {'pid': int(pid), 'is_windows': bool(IS_WINDOWS)})
    try:
        result = subprocess.run(argv, capture_output=True, text=True, timeout=5)
        return name_substring.lower() in result.stdout.lower()
    except Exception as e:
        logger.debug('[compat] is_process_named(%d) %s failed: %s', pid, argv[0], e)
        return False


def set_pipe_nonblocking(fd) -> bool:
    """Set a file descriptor / pipe to non-blocking mode on POSIX."""
    if IS_WINDOWS:
        return False
    try:
        import fcntl
        flags = fcntl.fcntl(fd, fcntl.F_GETFL)
        fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)
        return True
    except Exception as e:
        logger.debug('[compat] set_pipe_nonblocking failed: %s', e)
        return False


def safe_select_pipes(read_fds, timeout=0.2):
    """Wait until any of ``read_fds`` is readable or at EOF using ``select.poll()``."""
    import time
    if IS_WINDOWS:
        time.sleep(timeout)
        return list(read_fds)
    import select
    poller, waited = select.poll(), {}
    for stream in read_fds:
        try:
            descriptor = stream if isinstance(stream, int) else stream.fileno()
        except (ValueError, OSError):
            continue
        poller.register(descriptor, select.POLLIN)
        waited[descriptor] = stream
    if not waited:
        time.sleep(timeout)
        return []
    return [waited[fd] for fd, ev in poller.poll(timeout * 1000) if not ev & select.POLLNVAL]


def safe_signal(signum, handler):
    """Register a signal handler, returning the previous one or None if unavailable."""
    import signal
    try:
        return signal.signal(signum, handler)
    except (OSError, ValueError) as e:
        logger.debug('[compat] Cannot register signal %s: %s', signum, e)
        return None


def is_network_mount(path: str) -> bool:
    """Detect if *path* is on a network/FUSE mount."""
    return bool(_bridge.call('cmp_is_network_mount', {
        'path': path, 'is_linux': bool(IS_LINUX),
        'is_macos': bool(IS_MACOS), 'is_windows': bool(IS_WINDOWS),
    }))


def safe_shlex_split(command: str) -> list:
    """Split a shell command string into tokens, cross-platform."""
    return _bridge.call('cmp_shlex_split', {'command': command, 'posix': not IS_WINDOWS})
