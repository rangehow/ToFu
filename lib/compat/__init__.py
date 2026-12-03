"""lib/compat/ — Compatibility adapters and cross-platform OS shims."""

from lib.compat._platform import (
    HAS_PROCFS, IS_LINUX, IS_MACOS, IS_WINDOWS,
    get_command_shell_args, get_shell_args, get_temp_dir, get_username,
    is_network_mount, is_process_alive, is_process_named,
    powershell_args, safe_select_pipes, safe_shlex_split, safe_signal,
    set_pipe_nonblocking,
)

__all__ = [
    'IS_WINDOWS', 'IS_MACOS', 'IS_LINUX', 'HAS_PROCFS',
    'get_shell_args', 'get_command_shell_args', 'powershell_args',
    'get_username', 'get_temp_dir', 'is_process_alive', 'is_process_named',
    'set_pipe_nonblocking', 'safe_select_pipes', 'safe_signal',
    'is_network_mount', 'safe_shlex_split',
]
