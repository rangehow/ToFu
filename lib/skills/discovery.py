"""Bounded skill discovery across installed, curated, and online metadata (Rust-backed)."""

from __future__ import annotations

from lib.knowledge import _rust_bridge as _rb

_RESULT_LIMIT_DEFAULT = 5
_RESULT_LIMIT_MAX = 8


def _clamp_limit(limit: object) -> int:
    try:
        requested = int(str(limit or _RESULT_LIMIT_DEFAULT)[:16])
    except (TypeError, ValueError):
        requested = _RESULT_LIMIT_DEFAULT
    return max(1, min(requested, _RESULT_LIMIT_MAX))


def search_skill_catalog(query: str, *, limit: int = _RESULT_LIMIT_DEFAULT,
                         project_path: str | None = None, extra_paths: list[str] | None = None,
                         owner_user_id: int | None = None) -> list[dict]:
    if not str(query or '').strip():
        return []
    from lib.skills.catalog import get_catalog
    from lib.skills.registry import list_skills
    return list(_rb.call('skills_discovery_search_local', {
        'query': query, 'limit': limit, 'catalog': get_catalog(),
        'installed': list_skills(project_path, extra_paths=extra_paths, owner_user_id=owner_user_id),
    }, sanitize=True))


def search_skills(query: str, *, limit: int = _RESULT_LIMIT_DEFAULT, online: bool = True,
                  project_path: str | None = None, extra_paths: list[str] | None = None,
                  owner_user_id: int | None = None, online_search_fn=None) -> dict:
    result_limit = _clamp_limit(limit)
    local = search_skill_catalog(query, limit=result_limit, project_path=project_path,
                                 extra_paths=extra_paths, owner_user_id=owner_user_id)
    online_status = {'provider': 'clawhub', 'attempted': False, 'ok': True, 'verified_count': 0}
    remote: list[dict] = []
    if online:
        if online_search_fn is None:
            from lib.skills.online_catalog import search_online_skills
            online_search_fn = search_online_skills
        res = online_search_fn(query, limit=result_limit, include_unverified=False)
        if isinstance(res, dict):
            online_status = dict(res.get('online') or online_status)
            remote = [dict(r) for r in (res.get('catalog') or ()) if isinstance(r, dict) and r.get('installable')]
    from lib.skills.registry import list_skills
    return dict(_rb.call('skills_discovery_merge_search', {
        'local': local, 'remote': remote, 'online_status': online_status, 'limit': result_limit,
        'installed': list_skills(project_path, extra_paths=extra_paths, owner_user_id=owner_user_id),
    }, sanitize=True))


def render_skill_search(query: str, matches: list[dict], *, online_status: dict | None = None) -> str:
    return str(_rb.call('skills_discovery_render', {
        'query': query, 'matches': matches, 'online_status': online_status or {},
    }, sanitize=True))


__all__ = ['render_skill_search', 'search_skill_catalog', 'search_skills']
