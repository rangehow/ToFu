"""Pre-import guard for audit subprocesses; install via PYTHONPATH before lib.

Environment:
  TOFU_AUDIT_ALLOWED_ROOTS  os.pathsep list of archive/scratch roots writable
  TOFU_AUDIT_READ_DENY      os.pathsep list of real roots never readable
No network family may be created or connected. The guard cannot make a hostile
process safe; it prevents accidental production/credential reads and exits.
"""
from __future__ import annotations

import os
import socket
import sys

_allowed = tuple(os.path.realpath(item) for item in
                 filter(None, os.environ.get('TOFU_AUDIT_ALLOWED_ROOTS', '').split(os.pathsep)))
_denied = tuple(os.path.realpath(item) for item in
                filter(None, os.environ.get('TOFU_AUDIT_READ_DENY', '').split(os.pathsep)))


def _inside(path, roots):
    path = os.path.realpath(path)
    return any(path == root or path.startswith(root + os.sep) for root in roots)


def _audit(event, args):
    if event in {'socket.connect', 'socket.bind', 'socket.getaddrinfo',
                 'socket.gethostbyname', 'socket.gethostbyaddr'}:
        raise RuntimeError('audit guard: network prohibited: ' + event)
    if event == 'socket.__new__' and len(args) > 1 and args[1] in (socket.AF_INET, socket.AF_INET6):
        raise RuntimeError('audit guard: internet socket prohibited')
    if event == 'open' and args and isinstance(args[0], (str, bytes, os.PathLike)):
        try:
            path = os.fsdecode(args[0])
        except Exception:
            return
        if not os.path.isabs(path):
            # Relative opens used by shutil cleanup carry a dir_fd; absolute
            # roots are the only reliable boundary here.
            return
        if _denied and _inside(path, _denied):
            raise RuntimeError('audit guard: real data root read prohibited')
        mode = args[1] if len(args) > 1 and isinstance(args[1], str) else 'r'
        writes = any(flag in mode for flag in ('w', 'a', 'x', '+'))
        if writes and _allowed and not _inside(path, _allowed):
            raise RuntimeError('audit guard: write outside scratch prohibited: ' + path)


sys.addaudithook(_audit)
