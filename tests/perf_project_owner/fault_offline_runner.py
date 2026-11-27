"""Fail-closed Linux seccomp launcher for the synthetic, mocked-fetch tests.

Run this *from env -i* with HOME, TMPDIR and XDG directories in scratch.
It does not create that environment itself. No Python application modules are
imported. The filter survives exec and child creation; it denies all socket()
creation, including AF_UNIX, all connection/listener syscalls, and io_uring
(which could otherwise initiate network operations inside the kernel). Only
unnamed AF_UNIX socketpair() is allowed for Node's child-process IPC. No
inherited descriptors above stderr are passed to the target. Do not use this
launcher for the historical loopback or browser tests.

This is a network guard for reviewed test code, not a filesystem sandbox or a
proof against malicious native code exploiting other kernel interfaces.
"""
import ctypes
import errno
import os
import socket
import stat
import sys


class ArgComparison(ctypes.Structure):
    _fields_ = [('arg', ctypes.c_uint), ('op', ctypes.c_int),
                ('value', ctypes.c_uint64), ('mask', ctypes.c_uint64)]


def verify_clean_environment():
    allowed = {'PATH', 'LC_ALL', 'SCRATCH', 'HOME', 'TMPDIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME',
               'XDG_DATA_HOME', 'TOFU_DATA_DIR', 'TOFU_PROJECT_PATH'}
    extra = set(os.environ) - allowed
    if extra or not allowed.issubset(os.environ):
        raise RuntimeError(f'expected only explicit env -i scratch keys; unexpected={sorted(extra)}')
    scratch = os.path.realpath(os.environ['SCRATCH'])
    if not os.path.isdir(scratch):
        raise RuntimeError('scratch root does not exist')
    if os.environ['LC_ALL'] != 'C.UTF-8':
        raise RuntimeError('LC_ALL must be the explicit C.UTF-8 locale')
    for key in allowed - {'PATH', 'LC_ALL', 'SCRATCH'}:
        value = os.path.realpath(os.environ[key])
        if os.path.commonpath((scratch, value)) != scratch or not os.path.isdir(value):
            raise RuntimeError(f'{key} must name an existing scratch directory')


def close_inherited_descriptors():
    # A connected descriptor bypasses a socket-creation rule. Refuse even an
    # inherited standard stream if it is a socket, then close every extra fd.
    for fd in range(3):
        try:
            if stat.S_ISSOCK(os.fstat(fd).st_mode):
                raise RuntimeError(f'standard fd {fd} is a socket; refusing unconfined run')
        except OSError as error:
            if error.errno != errno.EBADF:
                raise
    # RLIMIT_NOFILE is only an allocation limit: an inherited fd may already
    # exceed its current soft limit. Enumerate the complete Linux fd table
    # instead of closing just 3..rlimit. Python is still single-threaded here.
    try:
        entries = os.listdir('/proc/self/fd')
    except OSError as error:
        raise RuntimeError('cannot enumerate inherited descriptors; refusing unconfined run') from error
    for entry in entries:
        if not entry.isdecimal() or int(entry) < 3:
            continue
        try:
            os.close(int(entry))
        except OSError as error:
            # The fd used by listdir is already closed when it returns.
            if error.errno != errno.EBADF:
                raise
    for entry in os.listdir('/proc/self/fd'):
        if not entry.isdecimal() or int(entry) < 3:
            continue
        try:
            os.fstat(int(entry))
        except OSError as error:
            if error.errno == errno.EBADF:
                continue
            raise
        raise RuntimeError(f'inherited fd {entry} remained open; refusing unconfined run')


def deny_network_sockets():
    try:
        library = ctypes.CDLL('libseccomp.so.2', use_errno=True)
    except OSError as error:
        raise RuntimeError('libseccomp unavailable; refusing unconfined run') from error
    library.seccomp_init.argtypes = [ctypes.c_uint32]
    library.seccomp_init.restype = ctypes.c_void_p
    library.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    library.seccomp_syscall_resolve_name.restype = ctypes.c_int
    library.seccomp_rule_add_array.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int,
                                               ctypes.c_uint, ctypes.POINTER(ArgComparison)]
    library.seccomp_rule_add_array.restype = ctypes.c_int
    library.seccomp_load.argtypes = [ctypes.c_void_p]
    library.seccomp_load.restype = ctypes.c_int
    library.seccomp_release.argtypes = [ctypes.c_void_p]
    context = library.seccomp_init(0x7fff0000)  # SCMP_ACT_ALLOW
    if not context:
        raise RuntimeError('seccomp_init failed; refusing unconfined run')
    try:
        denied = 0x00050000 | errno.EPERM  # SCMP_ACT_ERRNO(EPERM)
        for call in (b'socket', b'connect', b'bind', b'listen', b'accept', b'accept4',
                     b'io_uring_setup', b'io_uring_enter', b'io_uring_register', b'pidfd_getfd'):
            number = library.seccomp_syscall_resolve_name(call)
            if number < 0 or library.seccomp_rule_add_array(context, denied, number, 0, None) != 0:
                raise RuntimeError(f'cannot install {call!r} filter; refusing unconfined run')
        comparison = ArgComparison(0, 1, socket.AF_UNIX, 0)  # SCMP_CMP_NE
        number = library.seccomp_syscall_resolve_name(b'socketpair')
        if number < 0 or library.seccomp_rule_add_array(
                context, denied, number, 1, ctypes.byref(comparison)) != 0:
            raise RuntimeError('cannot install socketpair filter; refusing unconfined run')
        if library.seccomp_load(context) != 0:
            raise RuntimeError('seccomp_load failed; refusing unconfined run')
    finally:
        library.seccomp_release(context)
    # Check kernel enforcement before starting the target, not a JS/Python mock.
    for family in (socket.AF_UNIX, socket.AF_INET, socket.AF_INET6, socket.AF_NETLINK):
        try:
            probe = socket.socket(family, socket.SOCK_STREAM)
        except OSError as error:
            if error.errno != errno.EPERM:
                raise RuntimeError(f'socket({family}) isolation probe returned {error!r}') from error
        else:
            probe.close()
            raise RuntimeError(f'socket({family}) still allowed; refusing unconfined run')
    left, right = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    left.close(); right.close()
    try:
        socket.socketpair(socket.AF_INET, socket.SOCK_STREAM)
    except OSError as error:
        if error.errno != errno.EPERM:
            raise RuntimeError(f'non-UNIX socketpair probe returned {error!r}') from error
    else:
        raise RuntimeError('non-UNIX socketpair still allowed; refusing unconfined run')
    # Invalid arguments distinguish seccomp's EPERM from the ordinary EBADF /
    # EFAULT / EINVAL. No connection attempt reaches a socket or destination.
    libc = ctypes.CDLL(None, use_errno=True)
    libc.syscall.restype = ctypes.c_long
    for call in (b'connect', b'bind', b'listen', b'accept', b'accept4',
                 b'io_uring_setup', b'io_uring_enter', b'io_uring_register', b'pidfd_getfd'):
        number = library.seccomp_syscall_resolve_name(call)
        ctypes.set_errno(0)
        result = libc.syscall(ctypes.c_long(number), ctypes.c_long(-1),
                              ctypes.c_void_p(0), ctypes.c_long(0))
        if result != -1 or ctypes.get_errno() != errno.EPERM:
            raise RuntimeError(f'{call!r} isolation probe was not denied; refusing unconfined run')


if __name__ == '__main__':
    if len(sys.argv) < 2:
        raise SystemExit('supply the test command to execute')
    verify_clean_environment()
    close_inherited_descriptors()
    deny_network_sockets()
    # A convenience against accidentally invoking our configs naked. It is not
    # itself a security boundary: the kernel probes above are the proof.
    os.environ['TOFU_FAULT_SECCOMP'] = '1'
    print('seccomp verified: all socket() families denied; only unnamed AF_UNIX socketpair allowed', flush=True)
    os.execvp(sys.argv[1], sys.argv[1:])
