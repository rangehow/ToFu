"""Linux seccomp reduction for a synthetic SQLite Sidecar test process.

The Sidecar needs AF_INET stream sockets for its owned loopback TCP port.
The separate Python audit guard checks destinations; seccomp by itself does
not distinguish a loopback address from an external address.
"""
import ctypes
import errno
import socket


class ArgComparison(ctypes.Structure):
    _fields_ = [('arg', ctypes.c_uint), ('op', ctypes.c_int),
                ('datum_a', ctypes.c_uint64), ('datum_b', ctypes.c_uint64)]


def install():
    lib = ctypes.CDLL('libseccomp.so.2', use_errno=True)
    lib.seccomp_init.argtypes = [ctypes.c_uint32]
    lib.seccomp_init.restype = ctypes.c_void_p
    lib.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    lib.seccomp_syscall_resolve_name.restype = ctypes.c_int
    lib.seccomp_rule_add_array.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int,
                                           ctypes.c_uint, ctypes.POINTER(ArgComparison)]
    lib.seccomp_load.argtypes = [ctypes.c_void_p]
    lib.seccomp_release.argtypes = [ctypes.c_void_p]
    context = lib.seccomp_init(0x7fff0000)
    if not context:
        raise RuntimeError('cannot initialize seccomp')

    def deny(name, comparisons):
        number = lib.seccomp_syscall_resolve_name(name.encode('ascii'))
        items = (ArgComparison * len(comparisons))(*comparisons)
        result = (lib.seccomp_rule_add_array(context, 0x00050000 | errno.EPERM,
                                             number, len(items), items) if number >= 0 else -1)
        if result != 0:
            raise RuntimeError(f'cannot install seccomp socket rule: {name}, result={result}')

    try:
        # Deny domains other than UNIX and IPv4; deny all IPv4 types other
        # than stream (including the nonblocking/CLOEXEC flag bits via mask).
        # AF_UNIX=1 and AF_INET=2; libseccomp rejects two comparisons on
        # the same argument in one rule, so refuse zero and greater-than-two.
        deny('socket', [ArgComparison(0, 4, socket.AF_UNSPEC, 0)])
        deny('socket', [ArgComparison(0, 6, socket.AF_INET, 0)])
        for kind in (2, 3, 4, 5, 6, 10):  # known non-stream socket types
            deny('socket', [ArgComparison(0, 4, socket.AF_INET, 0),
                            ArgComparison(1, 7, 0xF, kind)])
        deny('socketpair', [ArgComparison(0, 1, socket.AF_UNIX, 0)])
        if lib.seccomp_load(context) != 0:
            raise RuntimeError('cannot activate seccomp')
    finally:
        lib.seccomp_release(context)
    for family, kind in ((socket.AF_INET, socket.SOCK_DGRAM),
                         (socket.AF_INET6, socket.SOCK_STREAM)):
        try:
            probe = socket.socket(family, kind)
        except OSError as error:
            if error.errno != errno.EPERM:
                raise RuntimeError('unexpected seccomp probe outcome') from error
        else:
            probe.close()
            raise RuntimeError('seccomp probe unexpectedly allowed a forbidden socket')
    return 'AF_UNIX plus IPv4 stream only; destination separately guarded'
