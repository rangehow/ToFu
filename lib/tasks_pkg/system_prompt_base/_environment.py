"""Environment + current-date sections (single-path Rust delegation to `tofu-tasks-core`)."""
from __future__ import annotations

import platform
import sys as _sys

from lib.log import get_logger
from lib.tasks_pkg._core_rust_bridge import call as _rust_call

logger = get_logger(__name__)


def _short_os_version() -> str:
    try:
        sysname = platform.system()
        rel = platform.release() or ''
        return _rust_call('system_prompt.short_os_version', {
            'sysname': sysname,
            'release': rel,
        })
    except Exception as e:
        logger.debug('[SysPrompt] platform lookup failed: %s', e)
        return 'unknown'


def section_environment(
    cwd: str,
    is_git: bool,
    model: str,
    extra_roots: list[str] | None = None,
    has_real_tools: bool = True,
) -> str:
    del model
    from lib.compat import get_command_shell_args
    shell_name = get_command_shell_args('')[0]
    return _rust_call('system_prompt.section_environment', {
        'cwd': cwd or '',
        'is_git': bool(is_git),
        'extra_roots': list(extra_roots) if extra_roots else [],
        'has_real_tools': bool(has_real_tools),
        'platform': _sys.platform,
        'shell_name': shell_name,
        'os_version': _short_os_version(),
    })


def section_current_date() -> str:
    return _rust_call('system_prompt.section_current_date', {})
