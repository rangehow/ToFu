"""Authenticated settings projections; runtime visibility stays in registry."""

from __future__ import annotations

from lib.knowledge import _rust_bridge as _rb
from lib.skills.paths import owner_global_skills_dir
from lib.skills.registry import list_skills


def skill_library(project_path: str | None, *, owner_user_id: int,
                  include_shadowed: bool = False) -> dict:
    rows = list_skills(project_path, owner_user_id=owner_user_id,
                       include_shadowed=include_shadowed)
    return _rb.call('skills_registry_project_library', {
        'rows': rows,
        'project_path': project_path,
        'global_dir': owner_global_skills_dir(owner_user_id),
    }, sanitize=True)
