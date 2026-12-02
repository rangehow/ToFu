"""Skill environment/credential bindings (vault-backed; key/metadata logic in Rust).

Plaintext secrets remain strictly in Python; only key names & redacted metadata cross IPC.
"""

from __future__ import annotations

import os

from lib.knowledge import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['declared_env', 'entry_name', 'env_name_from_entry', 'skill_env_status',
           'get_skill_env', 'set_skill_env', 'delete_skill_env', 'clear_skill_env',
           'exec_env_overlay', 'vault_has_env']


def _resolve_owner(owner_user_id: int | None) -> tuple[int | None, bool]:
    if owner_user_id is None:
        return None, False
    from lib.identity import PERSONAL_USER_ID, require_user_id
    owner = require_user_id(owner_user_id, context='skill credential')
    return owner, owner == PERSONAL_USER_ID


def _read_prefixes(skill_id: str, owner_user_id: int | None = None) -> tuple[str, ...]:
    owner, is_personal = _resolve_owner(owner_user_id)
    return tuple(_rb.call('skills_env_read_prefixes', {
        'skill_id': skill_id, 'owner_user_id': owner, 'is_personal': is_personal,
    }, sanitize=True))


def entry_name(skill_id: str, env_name: str, owner_user_id: int | None = None) -> str:
    owner, _ = _resolve_owner(owner_user_id)
    return str(_rb.call('skills_env_entry_name', {
        'skill_id': skill_id, 'env_name': env_name, 'owner_user_id': owner,
    }, sanitize=True))


def env_name_from_entry(entry: str, skill_id: str, owner_user_id: int | None = None) -> str | None:
    owner, is_personal = _resolve_owner(owner_user_id)
    return _rb.call('skills_env_name_from_entry', {
        'entry': entry, 'skill_id': skill_id, 'owner_user_id': owner, 'is_personal': is_personal,
    }, sanitize=True)


def declared_env(skill: dict) -> list[str]:
    return list(_rb.call('skills_env_declared', {
        'skill': {'requires_env': skill.get('requires_env'), 'primary_env': skill.get('primary_env')},
    }, sanitize=True))


def set_skill_env(skill_id: str, env_name: str, value: str, owner_user_id: int | None = None) -> dict:
    owner, _ = _resolve_owner(owner_user_id)
    v = _rb.call('skills_env_validate_set', {
        'skill_id': skill_id, 'env_name': env_name, 'owner_user_id': owner,
    }, sanitize=True)
    from lib.credentials_vault import set_entry
    return set_entry(v['entry_name'], value, note=v['note'])


def delete_skill_env(skill_id: str, env_name: str, owner_user_id: int | None = None) -> bool:
    from lib.credentials_vault import delete_entry
    suffix = str(env_name).strip().lower()
    removed = False
    for prefix in _read_prefixes(skill_id, owner_user_id):
        removed = delete_entry(prefix + suffix) or removed
    return removed


def vault_has_env(skill_id: str, env_name: str, owner_user_id: int | None = None) -> bool:
    from lib.credentials_vault import get_entry
    try:
        suffix = str(env_name).strip().lower()
        return any(get_entry(p + suffix) is not None for p in _read_prefixes(skill_id, owner_user_id))
    except Exception as e:
        logger.debug('[Skills.env] vault probe failed for %s: %s', skill_id, e)
        return False


def _skill_env_from(values: dict[str, str], prefixes: tuple[str, ...]) -> dict[str, str]:
    out: dict[str, str] = {}
    for prefix in reversed(prefixes):
        for entry, value in values.items():
            if entry.startswith(prefix):
                out[entry[len(prefix):].upper()] = value
    return out


def get_skill_env(skill_id: str, owner_user_id: int | None = None) -> dict[str, str]:
    from lib.credentials_vault import get_entries_with_prefixes
    prefixes = _read_prefixes(skill_id, owner_user_id)
    return _skill_env_from(get_entries_with_prefixes(prefixes), prefixes)


def get_skill_env_map(skill_id: str, owner_user_id: int | None = None) -> dict[str, dict]:
    from lib.credentials_vault import list_entries
    return dict(_rb.call('skills_env_map_metadata', {
        'entries': list_entries(), 'prefixes': list(_read_prefixes(skill_id, owner_user_id)),
    }, sanitize=True))


def skill_env_status(skill: dict, owner_user_id: int | None = None) -> list[dict]:
    from lib.credentials_vault import list_entries
    return list(_rb.call('skills_env_status', {
        'skill': {'requires_env': skill.get('requires_env'), 'primary_env': skill.get('primary_env')},
        'entries': list_entries(), 'prefixes': list(_read_prefixes(skill['id'], owner_user_id)),
    }, sanitize=True))


def clear_skill_env(skill_id: str, owner_user_id: int | None = None) -> int:
    from lib.credentials_vault import delete_entry, list_entries
    targets = _rb.call('skills_env_clear_targets', {
        'entries': list_entries(), 'prefixes': list(_read_prefixes(skill_id, owner_user_id)),
    }, sanitize=True)
    removed = sum(1 for entry in targets if delete_entry(entry))
    if removed:
        logger.info('[Skills.env] cleared %d vault binding(s) for %s', removed, skill_id)
    return removed


def exec_env_overlay(project_path: str | None = None, extra_paths: list[str] | None = None,
                     owner_user_id: int | None = None) -> dict[str, str]:
    try:
        from lib.credentials_vault import get_entries_with_prefixes
        from lib.skills.registry import list_skills
        enabled = [
            (skill, _read_prefixes(skill['id'], owner_user_id))
            for skill in list_skills(project_path, extra_paths=extra_paths, owner_user_id=owner_user_id)
            if skill.get('enabled', True)
        ]
        values = get_entries_with_prefixes(p for _, prefixes in enabled for p in prefixes)
        overlay: dict[str, str] = {}
        for skill, prefixes in enabled:
            for name in declared_env(skill):
                if name in os.environ:
                    overlay[name] = os.environ[name]
            overlay.update(_skill_env_from(values, prefixes))
        return overlay
    except Exception as e:
        logger.warning('[Skills.env] exec env overlay failed: %s', e)
        return {}
