"""Bounded Git request admission, private IPC and disposable workspace ownership."""
from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
import logging
import os
import shutil
import subprocess
import sys
import time

from .git_process import ProcessTree
from .git_resources import probe_budget
from .git_workspace import create_workspace, record_worker, retire_workspace
from .writes import WriteError, _write_rpc

logger = logging.getLogger(__name__)


def git_tools():
    return set(_write_rpc('overleaf_mcp.git_ops_tools', {}))


def workspace_usage(root, maximum_files):
    """Never follow source symlinks or enumerate an unbounded directory list."""
    res = _write_rpc('overleaf_mcp.git_ops_workspace_usage',
                     {'root': os.path.abspath(str(root)), 'maximum_files': maximum_files})
    return res['size'], res['count']


def write_request(path, value, maximum):
    _write_rpc('overleaf_mcp.git_ops_write_request',
               {'path': os.path.abspath(str(path)), 'value': value, 'maximum': maximum})


def validate_arguments(arguments):
    """The pinned Git tools have flat inputs plus the optional receipt control."""
    try:
        _write_rpc('overleaf_mcp.git_ops_validate_arguments', {'arguments': arguments})
    except WriteError:
        raise
    except (ValueError, TypeError, RecursionError) as exc:
        raise WriteError('git_arguments_invalid') from exc


class GitOperations:
    def __init__(self, *, budget=None, command=None, temporary_root=None, seconds=None):
        self.budget = probe_budget() if budget is None else budget
        try:
            checked = _write_rpc('overleaf_mcp.git_ops_validate_budget', {
                'memory_bytes': self.budget.memory_bytes,
                'workspace_bytes': self.budget.workspace_bytes,
                'seconds': seconds,
            })
        except WriteError:
            raise
        except (ValueError, TypeError) as exc:
            raise WriteError('git_budget_invalid') from exc
        self._limits = checked['limits']
        self.command = tuple(command or (sys.executable, '-m', 'tofu_overleaf_mcp.git_worker'))
        self.temporary_root = temporary_root
        self.seconds = checked['seconds']
        self.active = None
        self.sessions = 0
        self.last_usage = None

    @asynccontextmanager
    async def session(self):
        self.sessions += 1
        try:
            yield self
        finally:
            self.sessions -= 1
            if self.sessions == 0:
                await self.aclose()

    async def aclose(self):
        active = self.active
        if active is not None and active is not asyncio.current_task():
            active.cancel()
            await asyncio.gather(active, return_exceptions=True)

    async def invoke(self, name, arguments):
        if self.active is not None:
            raise WriteError('git_busy')
        if name not in git_tools():
            raise WriteError('git_tool_invalid')
        validate_arguments(arguments)
        self.active = asyncio.current_task()
        limits = self._limits
        started = time.monotonic()
        root = process = tree = None
        usage = {'budget': self.budget.report(), 'peak_memory_bytes': 0,
                 'peak_workspace_bytes': 0, 'peak_processes': 0}
        try:
            root = create_workspace(self.temporary_root)
            write_request(root / 'request.json', {'name': name, 'arguments': arguments,
                'memory_bytes': self.budget.memory_bytes, 'seconds': self.seconds,
                'workspace_bytes': self.budget.workspace_bytes}, limits['overleaf_git_request_bytes'])
            if workspace_usage(root, limits['overleaf_git_workspace_files'])[0] > self.budget.workspace_bytes:
                raise WriteError('git_workspace_limit')
            process = subprocess.Popen([*self.command, str(root)], stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=os.name != 'nt')
            tree = ProcessTree(process, self.budget.memory_bytes)
            record_worker(root, process.pid)
            (root / 'admitted').touch()
            while process.poll() is None:
                memory, processes = tree.sample()
                size, _ = workspace_usage(root, limits['overleaf_git_workspace_files'])
                usage['peak_memory_bytes'] = max(usage['peak_memory_bytes'], memory)
                usage['peak_workspace_bytes'] = max(usage['peak_workspace_bytes'], size)
                usage['peak_processes'] = max(usage['peak_processes'], processes)
                if memory > self.budget.memory_bytes:
                    raise WriteError('git_memory_limit')
                if processes > limits['overleaf_git_processes']:
                    raise WriteError('git_process_limit')
                if size > self.budget.workspace_bytes:
                    raise WriteError('git_workspace_limit')
                if time.monotonic() - started >= self.seconds:
                    raise TimeoutError('git_timeout')
                await asyncio.sleep(0.1)
            if process.returncode != 0:
                raise WriteError('git_worker_failed')
            if workspace_usage(root, limits['overleaf_git_workspace_files'])[0] > self.budget.workspace_bytes:
                raise WriteError('git_workspace_limit')
            return _write_rpc('overleaf_mcp.git_ops_read_result',
                              {'path': os.path.abspath(str(root / 'result.json')), 'name': name})
        finally:
            try:
                if tree is not None:
                    tree.close()
                elif process is not None:
                    process.kill()
                    process.wait(timeout=5)
            finally:
                try:
                    if root is not None:
                        try:
                            retire_workspace(root)
                            shutil.rmtree(root)
                        except OSError:
                            usage['cleanup_pending'] = True
                            logger.warning('Git workspace cleanup deferred')
                finally:
                    usage['elapsed_seconds'] = time.monotonic() - started
                    self.last_usage = usage
                    self.active = None
