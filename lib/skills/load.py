"""``load_skill`` progressive-disclosure loader (Rust-backed)."""

from __future__ import annotations

from lib.knowledge import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['load_skill', 'read_skill_resource', 'list_skill_files']

_SKILL_ID_MAX_CHARS = 128


def list_skill_files(package_dir: str, *, max_files: int = 2_000) -> list[dict]:
    return list(_rb.call('skills_load_list_files', {
        'package_dir': str(package_dir or ''), 'max_files': max_files,
    }, sanitize=True))


def _probe_known_tools(owner_user_id: int | None) -> tuple[list[str], bool]:
    known: set[str] = set()
    probe_ok = False
    try:
        from lib.tools.registry import all_specs
        for spec in all_specs():
            known.update(spec.provides or ())
        probe_ok = True
    except Exception as exc:
        logger.debug('[Skills] tool spec probe failed: %s', exc)
    if owner_user_id is not None:
        try:
            from lib.mcp.bridge_relay import relayed_bridge
            from lib.mcp.client import _state as mcp_state
            bridge = relayed_bridge(owner_user_id)
            if bridge is None:
                with mcp_state._bridge_lock:
                    bridge = (mcp_state._bridges or {}).get(owner_user_id)
            if bridge is not None and getattr(bridge, 'connected', False):
                known.update(ns for ns, _info, _disabled in bridge.tool_index_rows())
        except Exception as exc:
            logger.debug('[Skills] MCP tool probe failed: %s', exc)
    return sorted(known), probe_ok


def load_skill(skill_id: str, project_path: str | None = None,
               extra_paths: list[str] | None = None, owner_user_id: int | None = None,
               *, executable_catalog: list[dict] | None = None) -> str:
    from lib.skills.registry import get_skill, list_skills

    sid = (skill_id or '').strip()
    skill, available_ids, known_tools, probe_ok = None, [], [], False
    if sid and len(sid) <= _SKILL_ID_MAX_CHARS:
        skill = get_skill(sid, project_path, extra_paths=extra_paths, owner_user_id=owner_user_id)
        if skill is None:
            available_ids = [
                row['id'] for row in list_skills(project_path, extra_paths=extra_paths,
                                                 owner_user_id=owner_user_id)
                if row.get('enabled', True) and row.get('eligible', True)
            ]
        elif skill.get('requires_tools'):
            known_tools, probe_ok = _probe_known_tools(owner_user_id)

    res = _rb.call('skills_load_skill', {
        'skill_id': skill_id, 'skill': skill, 'available_ids': available_ids,
        'known_tools': known_tools, 'probe_ok': probe_ok,
        'executable_catalog': list(executable_catalog or ()),
    }, sanitize=True)
    if res.get('warning'):
        logger.warning('[Skills] %s', res['warning'])
    if res.get('loaded'):
        logger.info('[Skills] loaded %s hash=%s chars=%d files=%d',
                    sid, res['content_hash'], res['body_chars'], res['supporting_count'])
    return str(res['text'])


def read_skill_resource(skill_id: str, resource: str, *, cursor: int = 0,
                        project_path: str | None = None, extra_paths: list[str] | None = None,
                        owner_user_id: int | None = None) -> str:
    from lib.skills.registry import get_skill

    sid = str(skill_id or '').strip()
    skill = (get_skill(sid, project_path, extra_paths=extra_paths, owner_user_id=owner_user_id)
             if sid and len(sid) <= _SKILL_ID_MAX_CHARS else None)
    return str(_rb.call('skills_load_read_resource', {
        'skill_id': skill_id, 'skill': skill, 'resource': resource, 'cursor': cursor,
    }, sanitize=True))
