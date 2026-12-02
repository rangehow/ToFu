"""Make Tofu-started work yield to the servers: lowest CPU/I/O priority, first OOM victim."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
import os
import sys
import threading

from lib.log import get_logger
from lib.resource_control.contract import catalog_document
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

OOM_SCORE_ADJ_MAX = 1000
_SELF_OOM_SCORE_ADJ, _SHELL, _SYSTEM_PATH = '/proc/self/oom_score_adj', '/bin/sh', '/usr/bin:/bin'
_supported: str | None = None
_supported_lock = threading.Lock()


def _probe() -> str:
    policy = catalog_document()['process_priority']['work_process']
    res = _rust_call('runtime.work_process_priority.probe', {
        'platform': sys.platform, 'shell': _SHELL, 'oom_path': _SELF_OOM_SCORE_ADJ,
        'system_path': _SYSTEM_PATH, 'oom_score_adj': int(policy['oom_score_adj']),
        'nice': int(policy['nice']), 'io_class': str(policy['io_class']),
    })
    for msg in res['warnings']:
        logger.warning('%s', msg)
    return str(res['script'])


def _wrapper_script() -> str:
    global _supported
    if _supported is None:
        with _supported_lock:
            if _supported is None:
                _supported = _probe()
    return _supported


def work_process_argv(argv: Sequence[str], *, cwd: str | os.PathLike | None = None,
                      env: Mapping[str, str] | None = None) -> list[str]:
    command = list(argv)
    script = _wrapper_script() if command else ''
    if not script:
        return command
    return list(_rust_call('runtime.work_process_priority.wrap_argv', {
        'argv': [os.fspath(item) for item in command], 'script': script, 'shell': _SHELL,
        'cwd': None if cwd is None else os.fspath(cwd), 'exec_path_entries': list(os.get_exec_path(env)),
    }))


__all__ = ['OOM_SCORE_ADJ_MAX', 'work_process_argv']
