"""Select direct or isolated task execution without inspecting project contents (Rust-backed)."""
from __future__ import annotations

import os
from pathlib import Path
from typing import Literal

from lib.git_checkpoint_policy import git_policy_environment
from lib.git_runtime import GIT_METADATA_CWD, GIT_STALL_SECONDS, git_executable
from lib.project_mod import _rust_bridge

WorkspaceMode = Literal['direct', 'isolated']
WORKSPACE_MODES = frozenset({'direct', 'isolated'})


class WorkspacePolicyError(RuntimeError):
    """An explicit execution policy could not be safely resolved."""


def _mode(value: str, source: str) -> WorkspaceMode:
    return _rust_bridge.call('guard_parse_workspace_mode', {
        'value': value,
        'source': source,
    })


def resolve_workspace_mode(project_path: str | Path, *, cancel=None) -> WorkspaceMode:
    override = os.environ.get('TOFU_WORKSPACE_MODE')
    if override is not None:
        return _mode(override, 'TOFU_WORKSPACE_MODE')
    from lib.project_mod.activity_supervised_process import (
        ProcessCancelled, run_activity_supervised)
    try:
        from .workspace_lease import _checkout_binding
        binding = _checkout_binding(project_path)
        if binding is None:
            raise WorkspacePolicyError('Workspace policy requires a Git repository')
        result = run_activity_supervised(
            [git_executable(), f'--git-dir={binding[2]}',
             'config', '--local', '--get-all', 'tofu.workspaceMode'],
            cwd=GIT_METADATA_CWD, env=git_policy_environment(),
            stall_seconds=GIT_STALL_SECONDS, cancellation=cancel)
    except ProcessCancelled:
        raise
    except (OSError, RuntimeError) as error:
        raise WorkspacePolicyError(f'Workspace policy read failed: {error}') from error
    return _rust_bridge.call('guard_parse_git_workspace_mode', {
        'returncode': result.returncode,
        'stdout': result.stdout,
        'stderr': result.stderr,
    })
