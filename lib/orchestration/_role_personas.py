"""Read-only projection of runtime role persona designs."""

from __future__ import annotations


def role_persona(role: str | None = None):
    from lib.swarm.registry import AGENT_ROLES, get_role_model_hint

    def _one(name: str) -> dict:
        resolved = name if name in AGENT_ROLES else 'general'
        cfg = AGENT_ROLES.get(resolved) or {}
        return {
            'prompt': (cfg.get('system_prompt_suffix') or '').strip(),
            'whenToUse': (cfg.get('when_to_use') or '').strip(),
            'tier': get_role_model_hint(resolved),
        }

    return _one(role) if role is not None else {r: _one(r) for r in AGENT_ROLES}
