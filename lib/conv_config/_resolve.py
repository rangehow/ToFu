"""Public conversation config and settings resolvers (Rust-backed)."""

from __future__ import annotations

from typing import Mapping, Optional

from lib.context_experiment_flags import DEFAULT_CONTEXT_EXPERIMENT_FLAGS
from lib.log import get_logger
from lib.orchestration.chat_flow_selection import CHAT_FLOW_BUILTINS
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def resolve_conv_config(
    conv_settings: Optional[Mapping] = None,
    overrides: Optional[Mapping] = None,
    server_defaults: Optional[Mapping] = None,
    *,
    is_active: bool = True,
) -> dict:
    """Resolve the runtime config dict that goes to chat task endpoints."""
    res = _tail_call(
        'conv_config.resolve_config',
        {
            'conv_settings': dict(conv_settings or {}),
            'overrides': dict(overrides or {}),
            'server_defaults': dict(server_defaults or {}),
            'is_active': bool(is_active),
            'flow_builtins': sorted(CHAT_FLOW_BUILTINS),
            'experiment_blocks': list(DEFAULT_CONTEXT_EXPERIMENT_FLAGS.keys()),
        },
        sanitize=True,
        strict=False,
    )
    out = res['config']
    from lib.tools.gateway import normalize_disabled_tools
    out['disabledTools'] = normalize_disabled_tools(res['raw_disabled_tools'])

    from lib.desktop.remote import parse_remote_path, remote_worktree_enabled
    if remote_worktree_enabled():
        parsed = parse_remote_path(out['projectPath'])
        if parsed:
            out['project_remote'] = {'agent_id': parsed[0], 'root': parsed[1]}
            out['projectPath'] = ''

    from lib.tasks_pkg.plan_mode import normalize_interaction_mode_runtime_config
    return normalize_interaction_mode_runtime_config(out)


def _normalize_disabled_tools_setting(raw) -> list[str]:
    from lib.tools.gateway import normalize_disabled_tools
    return normalize_disabled_tools(raw)


def resolve_conv_settings(
    conv_settings: Optional[Mapping] = None,
    overrides: Optional[Mapping] = None,
) -> dict:
    """Resolve the per-conversation settings dict for server persistence."""
    res = _tail_call(
        'conv_config.resolve_settings',
        {
            'conv_settings': dict(conv_settings or {}),
            'overrides': dict(overrides or {}),
        },
        sanitize=True,
        strict=False,
    )
    out = res['settings']
    out['disabledTools'] = _normalize_disabled_tools_setting(res['raw_disabled_tools'])
    from lib.tasks_pkg.plan_mode import normalize_interaction_mode_conversation_settings
    return normalize_interaction_mode_conversation_settings(out)
