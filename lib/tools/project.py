"""lib/tools/project.py — Project co-pilot tool definitions (pure-Rust backed)."""

import copy
import os

from lib.tools import _rust_bridge as _bridge
from lib.tools.background_guidance import RUN_COMMAND_HANDOFF, RUN_COMMAND_STOP

RUN_COMMAND_START = 'Fresh subprocess starting in the project root'
RUN_COMMAND_DIRECTORY_KEYS = ('working_dir', 'workdir', 'cwd')

_CATALOG = _bridge.call(
    'tool_catalog_project',
    {'handoff': RUN_COMMAND_HANDOFF, 'stop': RUN_COMMAND_STOP},
)

PROJECT_TOOL_SEARCH_FILES = _CATALOG['PROJECT_TOOL_SEARCH_FILES']
PROJECT_TOOL_GREP_SEARCH = _CATALOG['PROJECT_TOOL_GREP_SEARCH']
PROJECT_TOOL_FIND = _CATALOG['PROJECT_TOOL_FIND']
PROJECT_TOOL_REPO_MAP = _CATALOG['PROJECT_TOOL_REPO_MAP']
PROJECT_TOOL_WRITE_FILE = _CATALOG['PROJECT_TOOL_WRITE_FILE']
PROJECT_TOOL_APPLY_DIFF = _CATALOG['PROJECT_TOOL_APPLY_DIFF']
PROJECT_TOOL_APPLY_DIFFS = _CATALOG['PROJECT_TOOL_APPLY_DIFFS']
PROJECT_TOOL_EDIT_FILE = _CATALOG['PROJECT_TOOL_EDIT_FILE']
PROJECT_TOOL_RUN_COMMAND = _CATALOG['PROJECT_TOOL_RUN_COMMAND']
PROJECT_TOOL_CHECK_BACKGROUND = _CATALOG['PROJECT_TOOL_CHECK_BACKGROUND']
PROJECT_TOOL_KILL_BACKGROUND = _CATALOG['PROJECT_TOOL_KILL_BACKGROUND']
READ_FILES_TOOL = _CATALOG['READ_FILES_TOOL']
del _CATALOG


def retired_edit_operation_error(operation):
    """Model-facing refusal for a legacy ``edit_file`` item ``operation``."""
    return _bridge.call(
        'project_retired_edit_operation_error',
        {'operation': operation},
        sanitize=True,
    )


def run_command_directory_error(arguments):
    """``(key, refusal)`` for a start-directory argument, else ``None``."""
    res = _bridge.call(
        'project_run_command_directory_error',
        {'arguments': dict(arguments) if hasattr(arguments, 'items') else {}},
        sanitize=True,
    )
    return (res[0], res[1]) if isinstance(res, list) and len(res) == 2 else None


def with_multiroot_hint(tools):
    """Compatibility copy; multi-root guidance now rides tail user context."""
    return copy.deepcopy(list(tools or ()))


def with_remote_hint(tools):
    """Compatibility copy; remote guidance now rides tail user context."""
    return copy.deepcopy(list(tools or ()))


PROJECT_TOOLS_UNIFIED = [
    PROJECT_TOOL_SEARCH_FILES, PROJECT_TOOL_FIND, PROJECT_TOOL_REPO_MAP,
    PROJECT_TOOL_WRITE_FILE, PROJECT_TOOL_EDIT_FILE,
    PROJECT_TOOL_RUN_COMMAND,
]

PROJECT_TOOLS_LEGACY = [
    PROJECT_TOOL_SEARCH_FILES, PROJECT_TOOL_FIND, PROJECT_TOOL_REPO_MAP,
    PROJECT_TOOL_WRITE_FILE, PROJECT_TOOL_APPLY_DIFF, PROJECT_TOOL_APPLY_DIFFS,
    PROJECT_TOOL_RUN_COMMAND,
]


def project_tools_for_runtime():
    """Return the model-visible project surface."""
    enabled = os.environ.get('TOFU_UNIFIED_EDIT_TOOL', '1').strip().lower()
    return (PROJECT_TOOLS_LEGACY if enabled in ('0', 'false', 'no', 'off')
            else PROJECT_TOOLS_UNIFIED)


PROJECT_TOOLS = PROJECT_TOOLS_UNIFIED
PROJECT_TOOL_NAMES = {
    'list_dir', 'search_files', 'grep_search', 'find_files', 'repo_map',
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'run_command', 'check_background_command', 'kill_background_command',
}

__all__ = [
    'READ_FILES_TOOL',
    'PROJECT_TOOL_SEARCH_FILES', 'PROJECT_TOOL_FIND', 'PROJECT_TOOL_REPO_MAP',
    'PROJECT_TOOL_WRITE_FILE', 'PROJECT_TOOL_EDIT_FILE',
    'PROJECT_TOOL_APPLY_DIFF', 'PROJECT_TOOL_APPLY_DIFFS',
    'PROJECT_TOOL_RUN_COMMAND',
    'PROJECT_TOOLS', 'PROJECT_TOOLS_UNIFIED', 'PROJECT_TOOLS_LEGACY',
    'PROJECT_TOOL_NAMES', 'project_tools_for_runtime',
    'retired_edit_operation_error',
    'RUN_COMMAND_START', 'RUN_COMMAND_DIRECTORY_KEYS', 'run_command_directory_error',
    'with_multiroot_hint',
    'with_remote_hint',
]
