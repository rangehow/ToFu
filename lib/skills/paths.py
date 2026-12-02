"""Owner-aware filesystem locations for installed skill packages (Rust-backed)."""

from __future__ import annotations

import os

from lib.identity import PERSONAL_USER_ID, require_user_id
from lib.knowledge import _rust_bridge as _rb
from lib.memory.storage import _dirs as memory_dirs

OWNER_GLOBAL_SKILLS_SUBPATH = os.path.join('skills', 'users')
PROJECT_SKILL_ROOTS: tuple[tuple[str, str, tuple[str, ...]], ...] = tuple(
    (s, v, tuple(m)) for s, v, m in _rb.call('skills_paths_project_roots', {}))


def extra_skill_project_paths(project_paths: object, primary: str | None) -> list[str]:
    if not isinstance(project_paths, (list, tuple)):
        return []
    return list(_rb.call('skills_paths_extra_projects', {
        'project_paths': list(project_paths), 'primary': primary}, sanitize=True))


def owner_global_skills_dir(owner_user_id: int) -> str:
    owner = require_user_id(owner_user_id, context='global skill storage')
    return os.path.join(memory_dirs._server_data_dir(), OWNER_GLOBAL_SKILLS_SUBPATH, str(owner))


def resolve_skill_install_dir(scope: str, project_path: str | None, *, owner_user_id: int | None) -> str:
    owner = (require_user_id(owner_user_id, context='global skill storage')
             if scope == 'global' and owner_user_id is not None else None)
    return str(_rb.call('skills_paths_resolve_install_dir', {
        'scope': scope, 'project_path': project_path, 'owner_user_id': owner,
        'server_data_dir': memory_dirs._server_data_dir(),
        'server_global_skills_dir': memory_dirs._server_global_skills_dir()}))


def skill_scan_dirs(project_path: str | None, extra_paths: list[str] | None,
                    *, owner_user_id: int | None) -> list[tuple[str, str]]:
    owner = (require_user_id(owner_user_id, context='skill registry')
             if owner_user_id is not None else None)
    rows = _rb.call('skills_paths_scan_dirs', {
        'project_path': project_path, 'extra_paths': list(extra_paths or ()),
        'owner_user_id': owner, 'is_personal': owner == PERSONAL_USER_ID if owner is not None else False,
        'server_data_dir': memory_dirs._server_data_dir(),
        'server_global_skills_dir': memory_dirs._server_global_skills_dir()})
    return [(r[0], r[1]) for r in rows]


def legacy_global_skills_dir() -> str:
    return memory_dirs._server_global_skills_dir()


__all__ = ['OWNER_GLOBAL_SKILLS_SUBPATH', 'PROJECT_SKILL_ROOTS', 'extra_skill_project_paths',
           'legacy_global_skills_dir', 'owner_global_skills_dir', 'resolve_skill_install_dir',
           'skill_scan_dirs']
