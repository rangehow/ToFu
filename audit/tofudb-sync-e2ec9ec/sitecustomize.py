"""Pre-import guard for this audit's isolated CPython probes, not an OS sandbox.

Use only with AUDIT_SANDBOX set to a task-created, symlink-free scratch root.
Standard-library files under /usr/lib and /usr/local/lib are admitted.  Landlock
and seccomp, when available, provide the separately reported native boundary.
"""
import builtins
import os
import sys

_root = os.environ.get('AUDIT_SANDBOX', '')
if not _root or not os.path.isabs(_root):
    raise RuntimeError('AUDIT_SANDBOX must be an absolute task-owned directory')
_root = os.path.normpath(_root)
_allowed = (_root, '/usr/lib', '/usr/local/lib')
sys._tofu_synthetic_audit_config_reads = set()


def _check(path):
    if isinstance(path, int):
        return
    path = os.path.abspath(os.fsdecode(path))
    if path == '/dev/null':
        return
    if not any(path == root or path.startswith(root + '/') for root in _allowed):
        raise PermissionError('audit guard: outside allowed paths')


def _audit(event, args):
    if event == 'open' and args:
        _check(args[0])
        if not isinstance(args[0], int):
            candidate = os.path.abspath(os.fsdecode(args[0]))
            for name in ('server_config.json', 'features.json'):
                if candidate == os.path.join(_root, 'data', 'config', name):
                    sys._tofu_synthetic_audit_config_reads.add(name)
    elif event in ('socket.connect', 'socket.bind', 'socket.getaddrinfo',
                   'socket.gethostbyname', 'socket.gethostbyaddr'):
        raise PermissionError('audit guard: networking disabled')


sys.addaudithook(_audit)
for _name in ('stat', 'lstat', 'access'):
    _original = getattr(os, _name)

    def _guard(path, *args, __original=_original, **kwargs):
        _check(path)
        return __original(path, *args, **kwargs)

    setattr(os, _name, _guard)

# Expose a sentinel only to establish load order in the probe.
sys._tofu_synthetic_audit_guard = True
