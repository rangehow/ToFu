"""lib/swarm/registry.py — Agent role definitions and model-tier resolution (Rust-backed)."""

import threading
from typing import Any

from lib.agent_verdict import VU_ROLE_PROMPT as _VU_ROLE_PROMPT_SHARED
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op

logger = get_logger(__name__)
_reg = _rust_op("registry")

_current_parent_model: str = ''
_resolved_tiers: dict[str, str] = {}
_tier_lock = threading.Lock()


def _derive_tiers(parent_model: str, *, provider_id: str = '',
                  providers: list | None = None,
                  owner_user_id: int | None = None,
                  tenant_id: str | None = None) -> dict[str, str]:
    from lib.model_profiles import select_model_for_tier
    return {
        tier: select_model_for_tier(
            tier, parent_model=parent_model, provider_id=provider_id,
            providers=providers, owner_user_id=owner_user_id,
            tenant_id=tenant_id)
        for tier in ('light', 'standard', 'heavy')
    }


def configure_model_tiers(
    user_model: str, *, owner_user_id: int | None = None,
    tenant_id: str | None = None,
) -> dict[str, str]:
    """Cache an inspectable snapshot; request-time calls still re-resolve."""
    global _current_parent_model, _resolved_tiers
    with _tier_lock:
        _current_parent_model = user_model
        _resolved_tiers = _derive_tiers(
            user_model,
            owner_user_id=owner_user_id,
            tenant_id=tenant_id,
        )
    logger.info('[Registry] Model tiers configured from %r → %s',
                user_model, _resolved_tiers)
    return dict(_resolved_tiers)


def resolve_model_for_tier(tier: str, parent_model: str = '', *,
                           role: str = '', provider_id: str = '',
                           providers: list | None = None,
                           owner_user_id: int | None = None,
                           tenant_id: str | None = None) -> str:
    """Resolve a role tier against the live configured model ecosystem."""
    parent = parent_model or _current_parent_model or ''
    if tier not in ('light', 'standard', 'heavy'):
        return parent
    from lib.model_profiles import select_model_for_tier
    return select_model_for_tier(
        tier, parent_model=parent, role=role, provider_id=provider_id,
        providers=providers, owner_user_id=owner_user_id,
        tenant_id=tenant_id)


class _TierProxy(dict):
    """A dict subclass that always reflects the current ``_resolved_tiers``."""

    def __getitem__(self, key: str) -> str:
        return _resolved_tiers.get(key, _current_parent_model)

    def get(self, key: str, default: str = '') -> str:     # type: ignore[override]
        return _resolved_tiers.get(key, default)

    def __repr__(self) -> str:
        return f'MODEL_TIERS({_resolved_tiers!r})'

    def __contains__(self, key: object) -> bool:
        return key in _resolved_tiers

    def keys(self):
        return _resolved_tiers.keys()

    def values(self):
        return _resolved_tiers.values()

    def items(self):
        return _resolved_tiers.items()

    def __iter__(self):
        return iter(_resolved_tiers)

    def __len__(self) -> int:
        return len(_resolved_tiers)


MODEL_TIERS: dict[str, str] = _TierProxy()  # type: ignore[assignment]

AGENT_ROLES: dict[str, dict[str, Any]] = _reg(
    "agent_roles", vu_role_prompt=_VU_ROLE_PROMPT_SHARED
)
# Preserve exact single-source object identity pinned by
# tests/orchestration/test_vu_prompt_single_source.py.
AGENT_ROLES['virtual_user']['system_prompt_suffix'] = _VU_ROLE_PROMPT_SHARED

_CATALOGUE_EXCLUDED_ROLES = frozenset(_reg("constants")["CATALOGUE_EXCLUDED_ROLES"])


def get_role_config(role: str) -> dict[str, Any]:
    """Get the full configuration dict for *role* (falls back to ``'general'``)."""
    if role not in AGENT_ROLES:
        logger.warning('Unknown agent role: %r — falling back to general', role)
    return AGENT_ROLES.get(role, AGENT_ROLES['general'])


def format_role_catalogue() -> str:
    """Return a multi-line "role: when_to_use + tools" listing for prompt injection."""
    from lib.swarm.tools import ARTIFACT_TOOLS, SUB_AGENT_DENYLIST, TEAM_MESSAGE_TOOL_NAMES
    return _reg(
        "format_role_catalogue",
        roles=AGENT_ROLES,
        artifact_names=[t['function']['name'] for t in ARTIFACT_TOOLS],
        denylist=sorted(SUB_AGENT_DENYLIST),
        team_msg_names=sorted(TEAM_MESSAGE_TOOL_NAMES),
    )


def get_role_system_suffix(role: str) -> str:
    """Get the system prompt suffix for a role."""
    return get_role_config(role).get('system_prompt_suffix', '')


def get_role_model_hint(role: str) -> str:
    """Get the model tier hint for a role (``'light'`` / ``'standard'`` / ``'heavy'``)."""
    return get_role_config(role).get('model_hint', 'standard')


def get_tools_for_role(role: str) -> list[str]:
    """Get tool name hints for a role (list of strings, not full schemas)."""
    return get_role_config(role).get('tools_hint', [])


def resolve_spawnable_role(name: str) -> str:
    """Map a freeform harness/role name onto a spawnable native role."""
    return _reg(
        "resolve_spawnable_role",
        name=name if isinstance(name, str) else (str(name) if name else None),
        roles=AGENT_ROLES,
    )


def scope_tools_for_spec(spec, all_tools: list) -> list:
    """Filter a full tool list for one :class:`SubTaskSpec`."""
    scoped = scope_tools_for_role(getattr(spec, 'role', 'general'), all_tools)
    spec_tools = [
        str(name).strip()
        for name in (getattr(spec, 'tools', None) or [])
        if str(name or '').strip()
    ]
    if not spec_tools:
        return scoped
    from lib.tool_input_repair import RENAMED_TOOL_NAMES
    from lib.tools.poll import BACKGROUND_TOOL_NAMES
    return _reg(
        "filter_scoped_tools_for_spec",
        scoped=[t for t in scoped if isinstance(t, dict)],
        spec_tools=spec_tools,
        renamed_tool_names=dict(RENAMED_TOOL_NAMES),
        background_tool_names=sorted(BACKGROUND_TOOL_NAMES),
    )


def scope_tools_for_role(role: str, all_tools: list) -> list:
    """Filter a full tool list to only those appropriate for *role*."""
    from lib.swarm.message_contract import CONTRACT
    from lib.swarm.tools import SUB_AGENT_DENYLIST, TEAM_MESSAGE_TOOL_NAMES
    hints = get_tools_for_role(role)
    return _reg(
        "scope_tools_for_role",
        hints=list(hints or []),
        all_tools=list(all_tools or []),
        denylist=sorted(SUB_AGENT_DENYLIST),
        team_msg_names=sorted(TEAM_MESSAGE_TOOL_NAMES),
        message_contract=CONTRACT,
    )
