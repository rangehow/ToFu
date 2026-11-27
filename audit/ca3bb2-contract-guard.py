"""Pre-import guard for ca3bb2-contract-probe.py; copy to scratch as sitecustomize.py.

Linux x86-64 only. Enter Landlock and a restrictive seccomp filter before any
project import; fail closed if either kernel mechanism is unavailable. The
Python audit/stat layer adds path-metadata and DNS checks, but is not itself an
OS sandbox. See the probe and its run receipt for the exact isolation scope.
"""
import ctypes
import errno
import hashlib  # Load shared libraries before filesystem restriction.
import json
import os
import socket
import sys
import uuid

if any(name == 'lib' or name.startswith('lib.') for name in sys.modules):
    raise RuntimeError('guard was imported after project code')
if os.uname().machine != 'x86_64':
    raise RuntimeError('this seccomp syscall table supports x86_64 only')

SCRATCH = os.path.realpath(os.environ['PROBE_SCRATCH'])
SOURCE = os.path.realpath(os.environ['PROBE_SOURCE'])
STDLIB = os.path.realpath(os.path.join(sys.base_prefix, 'lib', 'python3.12'))
if not SOURCE.startswith(SCRATCH + os.sep) or os.getcwd() != SCRATCH:
    raise RuntimeError('source and working directory must be inside scratch')
if os.environ.get('TOFU_DATA_DIR') != os.path.join(SCRATCH, 'data'):
    raise RuntimeError('data directory is not the synthetic scratch data directory')
if any(key in os.environ for key in ('TOFU_STORAGE_TOKEN', 'TOFU_STORAGE_CONNECTION_FILE', 'PORT')):
    raise RuntimeError('inherited storage or server settings')
if os.environ.get('PYTHONPATH') != os.path.join(SCRATCH, 'guard') + ':' + SOURCE:
    raise RuntimeError('unexpected PYTHONPATH')

# Only scratch and the interpreter's stdlib/site-packages are readable. Only
# scratch is writable. Landlock does not mediate stat(2), so metadata is also
# guarded below. It is inherited by any child (but exec/fork are denied too).
libc = ctypes.CDLL(None, use_errno=True)
ABI = libc.syscall(444, 0, 0, 1)
if ABI < 1:
    raise OSError(ctypes.get_errno(), 'Landlock unavailable')

class _Ruleset(ctypes.Structure):
    _fields_ = [('handled_access_fs', ctypes.c_uint64)]

class _PathRule(ctypes.Structure):
    _fields_ = [('allowed_access', ctypes.c_uint64), ('parent_fd', ctypes.c_int32)]

mask = (1 << 13) - 1
if ABI >= 2:
    mask |= 1 << 13  # REFER
if ABI >= 3:
    mask |= 1 << 14  # TRUNCATE
attr = _Ruleset(mask)
rsfd = libc.syscall(444, ctypes.byref(attr), ctypes.sizeof(attr), 0)
if rsfd < 0:
    raise OSError(ctypes.get_errno(), 'Landlock ruleset')
for path, allowed in ((SCRATCH, mask), (STDLIB, (1 << 0) | (1 << 2) | (1 << 3))):
    fd = os.open(path, getattr(os, 'O_PATH', 0o10000000) | os.O_CLOEXEC)
    rule = _PathRule(allowed, fd)
    if libc.syscall(445, rsfd, 1, ctypes.byref(rule), 0) < 0:
        raise OSError(ctypes.get_errno(), 'Landlock add rule')
    os.close(fd)
if libc.prctl(38, 1, 0, 0, 0) < 0:
    raise OSError(ctypes.get_errno(), 'PR_SET_NO_NEW_PRIVS')
if libc.syscall(446, rsfd, 0) < 0:
    raise OSError(ctypes.get_errno(), 'Landlock restrict')
os.close(rsfd)

# Deny all socket operations, io_uring, and process creation/execution at the
# syscall layer. Includes IPv4, IPv6, DNS, AF_UNIX and native-library callers.
# It cannot revoke already-open inherited descriptors, nor is it a complete
# general-purpose container; the runner inherits only its normal stdio.
class _Filter(ctypes.Structure):
    _fields_ = [('code', ctypes.c_ushort), ('jt', ctypes.c_ubyte),
                ('jf', ctypes.c_ubyte), ('k', ctypes.c_uint32)]

class _Program(ctypes.Structure):
    _fields_ = [('len', ctypes.c_ushort), ('filter', ctypes.POINTER(_Filter))]

# Verify the syscall architecture and reject the x32 syscall-number space.
filters = [_Filter(0x20, 0, 0, 4),
           _Filter(0x15, 1, 0, 0xc000003e),
           _Filter(0x06, 0, 0, 0x80000000),
           _Filter(0x20, 0, 0, 0),
           _Filter(0x35, 0, 1, 0x40000000),
           _Filter(0x06, 0, 0, 0x00050000 | errno.EPERM)]
for nr in (41, 42, 43, 44, 45, 46, 47, 49, 50, 53, 56, 57, 58, 59,
           288, 299, 307, 322, 425, 426, 427, 435):
    filters += [_Filter(0x15, 0, 1, nr),
                _Filter(0x06, 0, 0, 0x00050000 | errno.EPERM)]
filters.append(_Filter(0x06, 0, 0, 0x7fff0000))
array = (_Filter * len(filters))(*filters)
program = _Program(len(filters), array)
if libc.prctl(22, 2, ctypes.byref(program), 0, 0) < 0:
    raise OSError(ctypes.get_errno(), 'seccomp filter')

_original_stat, _original_lstat, _original_access = os.stat, os.lstat, os.access
_resolving = False
CONFIG_READS = set()
DENIED = []

def _path(path):
    global _resolving
    if path is None:
        return SCRATCH
    if isinstance(path, int):
        return None
    _resolving = True
    try:
        return os.path.realpath(os.path.abspath(os.fsdecode(os.fspath(path))))
    finally:
        _resolving = False

def _check(path, operation):
    resolved = _path(path)
    if resolved is None:
        return
    if not any(resolved == root or resolved.startswith(root + os.sep)
               for root in (SCRATCH, STDLIB)):
        DENIED.append(operation)
        raise PermissionError('probe blocked external path')
    if operation == 'open' and resolved in {
        os.path.join(SCRATCH, 'data', 'config', 'server_config.json'),
        os.path.join(SCRATCH, 'data', 'config', 'features.json'),
    }:
        CONFIG_READS.add(os.path.basename(resolved))

def _stat(path, *args, **kwargs):
    if not _resolving:
        if kwargs.get('dir_fd') is not None:
            raise PermissionError('dir_fd stat is not supported')
        _check(path, 'stat')
    return _original_stat(path, *args, **kwargs)

def _lstat(path, *args, **kwargs):
    if not _resolving:
        if kwargs.get('dir_fd') is not None:
            raise PermissionError('dir_fd lstat is not supported')
        _check(path, 'lstat')
    return _original_lstat(path, *args, **kwargs)

def _access(path, *args, **kwargs):
    if not _resolving:
        if kwargs.get('dir_fd') is not None:
            raise PermissionError('dir_fd access is not supported')
        _check(path, 'access')
    return _original_access(path, *args, **kwargs)

os.stat, os.lstat, os.access = _stat, _lstat, _access

def _audit(event, args):
    if event in ('open', 'os.listdir', 'os.scandir'):
        _check(args[0] if args else None, event)
    elif event.startswith(('socket.', 'subprocess.')) or event in (
            'os.system', 'os.fork', 'os.forkpty', 'os.exec', 'os.posix_spawn'):
        DENIED.append(event)
        raise PermissionError('probe blocked network or process execution')

sys.addaudithook(_audit)
