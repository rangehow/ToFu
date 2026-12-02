"""Single source of truth for the assistant's project-local artifacts (Rust-backed)."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call

ARTIFACT_PREFIX = '.tofu'
FILE_HISTORY_ROOT_DIR = '.tofu'
TRASH_DIR = '.tofu_trash'
SANDBOX_DIR = '.tofu_sandbox'
ENV_MARKER_FILE = '.tofu_env.json'
USER_PROFILE_FILE = '.tofu_user_profile.md'
USER_PROFILE_PENDING_FILE = '.tofu_user_profile_pending.json'
USER_CONTEXT_FILE = '.tofu_user_context.json'
USER_CONTEXT_CHANGES_FILE = '.tofu_user_context_changes.json'
WORKTREES_DIR = '.tofu_worktrees'
GITIGNORE_PATTERN = '.tofu*'

KNOWN_ARTIFACT_NAMES = (
    FILE_HISTORY_ROOT_DIR, TRASH_DIR, SANDBOX_DIR, ENV_MARKER_FILE,
    USER_PROFILE_FILE, USER_PROFILE_PENDING_FILE,
    USER_CONTEXT_FILE, USER_CONTEXT_CHANGES_FILE,
)


def is_agent_artifact(name: str) -> bool:
    """True if ``name`` is an agent-written ``.tofu*`` artifact."""
    return bool(_tail_call('agent_loop.is_agent_artifact', {'name': name if isinstance(name, str) else ''}))


__all__ = [
    'ARTIFACT_PREFIX',
    'FILE_HISTORY_ROOT_DIR', 'TRASH_DIR', 'SANDBOX_DIR', 'ENV_MARKER_FILE',
    'USER_PROFILE_FILE', 'USER_PROFILE_PENDING_FILE',
    'USER_CONTEXT_FILE', 'USER_CONTEXT_CHANGES_FILE',
    'WORKTREES_DIR', 'KNOWN_ARTIFACT_NAMES', 'GITIGNORE_PATTERN',
    'is_agent_artifact',
]
