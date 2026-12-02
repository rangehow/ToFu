"""Remote-worktree binding contract (RWA 拍板 3A — same-name routing)."""
from __future__ import annotations

import os

from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def remote_worktree_enabled() -> bool:
    return (os.environ.get('TOFU_REMOTE_WORKTREE', '')
            or '').strip().lower() in ('1', 'true', 'yes', 'on')


def remote_worktree_binding(cfg):
    return _rust_call('desktop_remote_worktree_binding', {
        'enabled': remote_worktree_enabled(),
        'cfg': cfg,
    }, sanitize=True)


def parse_remote_path(project_path):
    res = _rust_call('desktop_remote_parse_remote_path', {
        'project_path': str(project_path or ''),
    })
    return (res[0], res[1]) if res is not None else None


def validate_remote_binding(agent_id, root, user_id=''):
    enabled = remote_worktree_enabled()
    agents = []
    if enabled:
        from lib.desktop import online_agents
        agents = online_agents()
    res = _rust_call('desktop_remote_validate_binding', {
        'enabled': enabled,
        'agent_id': str(agent_id),
        'root': str(root),
        'user_id': str(user_id or ''),
        'online_agents': agents,
    }, sanitize=True)
    return res['binding'], res['error']


def parse_workspace_path(project_path):
    return _rust_call('desktop_remote_parse_workspace_path', {
        'project_path': str(project_path or ''),
    })


def distributed_workspace_binding(cfg):
    return _rust_call('desktop_remote_distributed_workspace_binding', {
        'cfg': cfg,
    }, sanitize=True)
