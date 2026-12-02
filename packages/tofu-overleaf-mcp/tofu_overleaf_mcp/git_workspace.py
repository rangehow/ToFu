"""Private reconstructible Git workspaces and bounded crash reclamation."""
from __future__ import annotations

import getpass
import hashlib
import os
from pathlib import Path
import shutil
import signal
import stat
import tempfile

import psutil

from .writes import WriteError, _write_rpc


def identity(pid):
    return {'pid': pid, 'created': psutil.Process(pid).create_time()}


def alive(value):
    try:
        checked = _write_rpc('overleaf_mcp.git_workspace_validate_alive_record', {'value': value})
        if not checked['valid']:
            return True
        process = psutil.Process(checked['pid'])
        return process.create_time() == checked['created'] and process.status() != psutil.STATUS_ZOMBIE
    except psutil.NoSuchProcess:
        return False
    except (psutil.AccessDenied, KeyError, TypeError, ValueError):
        return True


def private_root(override=None):
    owner = str(os.getuid()) if hasattr(os, 'getuid') else hashlib.sha256(getpass.getuser().encode()).hexdigest()[:16]
    root = Path(override) if override else Path(tempfile.gettempdir()) / ('tofu-overleaf-git-' + owner)
    root.mkdir(mode=0o700, exist_ok=True)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or (hasattr(os, 'getuid') and
            (info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) & 0o077)):
        raise WriteError('git_workspace_owner')
    return root


def sweep(root):
    plan = _write_rpc('overleaf_mcp.git_workspace_plan_sweep', {'root': os.path.abspath(str(root))})
    remaining, maximum = plan['total'], plan['maximum']
    for item in plan['candidates']:
        path = Path(item['path'])
        try:
            if not item['retired'] and alive(item['parent']):
                continue
            worker = item['worker']
            if worker and alive(worker):
                process = psutil.Process(worker['pid'])
                if process.cmdline()[-1:] != [str(path)]:
                    continue
                children = process.children(recursive=True)
                if os.name != 'nt' and os.getpgid(process.pid) == process.pid:
                    os.killpg(process.pid, signal.SIGKILL)
                else:
                    for child in children:
                        child.kill()
                    process.kill()
                _, running = psutil.wait_procs([process, *children], timeout=1)
                if any(p.status() != psutil.STATUS_ZOMBIE for p in running):
                    raise WriteError('git_workspace_cleanup')
            shutil.rmtree(path)
            remaining -= 1
        except (KeyError, ValueError, FileNotFoundError, psutil.NoSuchProcess):
            continue
    if remaining >= maximum:
        raise WriteError('git_workspace_capacity')


def create_workspace(override=None):
    base = private_root(override)
    sweep(base)
    root = Path(tempfile.mkdtemp(prefix='job-', dir=base))
    try:
        _write_rpc('overleaf_mcp.git_workspace_update_marker', {
            'root': os.path.abspath(str(root)), 'mode': 'create', 'parent': identity(os.getpid()),
        })
    except BaseException:
        shutil.rmtree(root)
        raise
    return root


def record_worker(root, pid):
    _write_rpc('overleaf_mcp.git_workspace_update_marker', {
        'root': os.path.abspath(str(root)), 'mode': 'worker', 'worker': identity(pid),
    })


def retire_workspace(root):
    """Mark an exited job reclaimable even while its transport remains alive."""
    _write_rpc('overleaf_mcp.git_workspace_update_marker', {
        'root': os.path.abspath(str(root)), 'mode': 'retire',
    })
