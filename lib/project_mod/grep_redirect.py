"""Runtime shell rewrite for filesystem grep segments in ``run_command``.

All command-text slicing, grep segment detection, runtime-expansion checking,
and ``rg`` / hardened-GNU splice planning live in the standalone pure-Rust
``tofu-project`` engine (``packages/tofu-project/src/grep_redirect.rs``). This
module retains only the local host ``timeout`` binary probe/cache and existing
environment variable reads.
"""

from __future__ import annotations

import os
import re as _re
import shutil
import subprocess
from dataclasses import dataclass

from lib.log import get_logger
from lib.project_mod import _rust_bridge, grep_rg_translate
from lib.project_mod.config import IGNORE_DIRS

logger = get_logger(__name__)

_TIMEOUT_ARGS_CACHE: dict[str, tuple] = {}
_TIMEOUT_BINARY_CACHE: dict[str, str] = {}


def _timeout_binary_args(binary):
    """Probe one timeout binary's advertised options (process-local cache)."""
    cached = _TIMEOUT_ARGS_CACHE.get(binary)
    if cached is not None:
        return cached
    try:
        probe = subprocess.run(
            [binary, '--help'], capture_output=True, text=True,
            timeout=2, check=False)
        help_text = f'{probe.stdout}\n{probe.stderr}'
    except (OSError, subprocess.SubprocessError):
        help_text = ''
    args = []
    if '--verbose' in help_text:
        args.append('--verbose')
    if '--signal' in help_text:
        args.append('--signal=TERM')
    elif _re.search(r'(?m)(?:^|[\s,])-s(?:[\s,=]|$)', help_text):
        args.extend(('-s', 'TERM'))
    if '--kill-after' in help_text:
        args.append('--kill-after=2s')
    elif _re.search(r'(?m)(?:^|[\s,])-k(?:[\s,=]|$)', help_text):
        args.extend(('-k', '2s'))
    result = tuple(args)
    if len(_TIMEOUT_ARGS_CACHE) >= 4:
        _TIMEOUT_ARGS_CACHE.clear()
    _TIMEOUT_ARGS_CACHE[binary] = result
    return result


def resolve_timeout_binary():
    """``shutil.which('timeout')`` per server ``PATH`` value (process-local)."""
    path_value = os.environ.get('PATH', os.defpath)
    cached = _TIMEOUT_BINARY_CACHE.get(path_value)
    if cached is not None and os.access(cached, os.X_OK):
        return cached
    binary = shutil.which('timeout')
    if len(_TIMEOUT_BINARY_CACHE) >= 4:
        _TIMEOUT_BINARY_CACHE.clear()
    if binary:
        _TIMEOUT_BINARY_CACHE[path_value] = binary
    else:
        _TIMEOUT_BINARY_CACHE.pop(path_value, None)
    return binary


def _default_timeout_wrap():
    """Env-driven segment deadline for direct (non-run_command) planners."""
    try:
        seconds = float(os.environ.get('TOFU_GREP_REDIRECT_DEADLINE_S', '40'))
    except (TypeError, ValueError):
        seconds = 40.0
    if seconds <= 0:
        return None
    binary = resolve_timeout_binary()
    if not binary:
        return None
    return (binary, _timeout_binary_args(binary), int(seconds))


@dataclass
class GrepRedirectPlan:
    rewritten: object = None
    refused_segment: object = None
    refusal_reason: object = None
    n_redirected: int = 0
    backend: str = ''
    elapsed: float = 0.0


def plan_grep_redirect(command, cwd, timeout_wrap=None):
    """Rewrite filesystem grep segments to rg (preferred) or hardened GNU."""
    if os.name != 'posix' or not command or not command.strip():
        return None
    if timeout_wrap is None:
        timeout_wrap = _default_timeout_wrap()
    serialized_wrap = None
    if timeout_wrap:
        binary, args, seconds = timeout_wrap
        serialized_wrap = [binary, list(args), int(seconds)]
    use_rg = os.environ.get('TOFU_GREP_RG', '1') != '0'
    grep_override = os.environ.get('TOFU_GREP_EXECUTABLE', '').strip()
    rg_bin = None
    if use_rg:
        # Honor TOFU_GREP_FORCE_GNU and TOFU_GREP_EXECUTABLE through rg_executable()
        # and grep_rg_translate's exact disable checks.
        if (not grep_override
                and os.environ.get('TOFU_GREP_FORCE_GNU', '').strip().lower()
                not in ('1', 'true', 'yes', 'on')):
            rg_bin = grep_rg_translate.rg_executable()
    raw = _rust_bridge.call('plan_grep_redirect', {
        'command': command,
        'cwd': os.fspath(cwd) if cwd is not None else '',
        'timeout_wrap': serialized_wrap,
        'use_rg': bool(use_rg),
        'rg_bin': rg_bin,
        'grep_executable_override': grep_override,
        'ignore_dirs': sorted(IGNORE_DIRS),
    })
    if raw is None:
        return None
    return GrepRedirectPlan(
        rewritten=raw['rewritten'],
        refused_segment=raw['refused_segment'],
        refusal_reason=raw['refusal_reason'],
        n_redirected=int(raw['n_redirected']),
        backend=raw['backend'],
        elapsed=float(raw['elapsed']),
    )


__all__ = ['GrepRedirectPlan', 'plan_grep_redirect']
