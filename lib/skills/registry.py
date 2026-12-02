"""Installed skill-package enumeration and lifecycle mutations (Rust-backed)."""

from __future__ import annotations

import os
import stat
import threading

from lib.error_envelope import BadRequest
from lib.knowledge import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['list_skills', 'get_skill', 'uninstall_skill', 'set_skill_enabled', 'set_skill_scope']

_skills_cache: dict = {}
_skills_cache_lock = threading.Lock()
_SKILLS_CACHE_MAX = 128
_SKILL_ROOT_MAX_PACKAGES = 2_000
_SKILL_ROOT_MAX_SCANNED_ENTRIES = 4_096


def _skill_scan_dirs(project_path, extra_paths, owner_user_id=None):
    from lib.skills.paths import skill_scan_dirs
    return skill_scan_dirs(project_path, extra_paths, owner_user_id=owner_user_id)


def _skill_package_entries(dirpath: str, scope: str) -> list[tuple[str, str, int]]:
    """Snapshot ``(id, SKILL.md, mtime_ns)`` with one no-follow file stat."""
    packages: list[tuple[str, str, int]] = []
    if not os.path.isdir(dirpath):
        return packages
    try:
        iterator = os.scandir(dirpath)
    except OSError as exc:
        logger.warning('[Skills] cannot scan skill root %s: %s', dirpath, exc)
        return packages
    scanned = 0
    with iterator:
        for entry in iterator:
            scanned += 1
            if scanned > _SKILL_ROOT_MAX_SCANNED_ENTRIES:
                logger.warning('[Skills] skill root scan capped at %d entries: %s',
                               _SKILL_ROOT_MAX_SCANNED_ENTRIES, dirpath)
                break
            if entry.name.startswith('.') or (scope == 'project' and entry.name == 'global'):
                continue
            try:
                if not entry.is_dir(follow_symlinks=False):
                    continue
                skill_md = os.path.join(entry.path, 'SKILL.md')
                metadata = os.stat(skill_md, follow_symlinks=False)
            except OSError:
                continue
            if not stat.S_ISREG(metadata.st_mode):
                continue
            packages.append((entry.name, skill_md, metadata.st_mtime_ns))
            if len(packages) >= _SKILL_ROOT_MAX_PACKAGES:
                logger.warning('[Skills] skill root package cap reached: %s', dirpath)
                break
    return sorted(packages, key=lambda row: row[0])


def _skill_scan_fingerprint(dirs):
    return tuple(
        (d, scope, tuple((e, m) for e, _, m in _skill_package_entries(d, scope)))
        for d, scope in dirs)


def _refresh_eligibility(skills, owner_user_id=None):
    from lib.memory.storage._files import _check_memory_eligible
    out = []
    for mem in skills:
        mem = dict(mem)
        mem['eligible'], mem['ineligible_reasons'] = _check_memory_eligible(
            mem, owner_user_id=owner_user_id)
        out.append(mem)
    return out


def _invalidate_skills_cache():
    with _skills_cache_lock:
        _skills_cache.clear()


def list_skills(project_path: str | None = None, extra_paths: list[str] | None = None,
                owner_user_id: int | None = None, *, include_shadowed: bool = False) -> list[dict]:
    from lib.memory.storage import _memory_from_file, run_storage_migrations

    dirs = _skill_scan_dirs(project_path, extra_paths, owner_user_id)
    cache_key = (tuple(dirs), include_shadowed)
    fp = _skill_scan_fingerprint(dirs)
    with _skills_cache_lock:
        cached = _skills_cache.get(cache_key)
    if cached is not None and cached[0] == fp:
        return _refresh_eligibility(cached[1], owner_user_id)

    run_storage_migrations(project_path, extra_paths)
    fp = _skill_scan_fingerprint(dirs)
    raw_rows = [
        mem for directory, scope in dirs
        for entry, skill_md, _ in _skill_package_entries(directory, scope)
        if (mem := _memory_from_file(
            skill_md, scope=scope, package_dir=os.path.dirname(skill_md),
            memory_id_override=entry, owner_user_id=owner_user_id))
    ]
    skills = list(_rb.call('skills_registry_dedup_annotate', {
        'rows': raw_rows, 'include_shadowed': bool(include_shadowed),
    }, sanitize=True))
    with _skills_cache_lock:
        if len(_skills_cache) >= _SKILLS_CACHE_MAX:
            _skills_cache.clear()
        _skills_cache[cache_key] = (fp, skills)
    return _refresh_eligibility(skills, owner_user_id)


def get_skill(skill_id: str, project_path: str | None = None, extra_paths: list[str] | None = None,
              owner_user_id: int | None = None, *, skill_ref: str | None = None) -> dict | None:
    for s in list_skills(project_path, extra_paths=extra_paths, owner_user_id=owner_user_id,
                         include_shadowed=bool(skill_ref)):
        if s['id'] == skill_id and (not skill_ref or s['skill_ref'] == skill_ref):
            return s
    return None


def uninstall_skill(skill_id: str, project_path: str | None = None,
                    extra_paths: list[str] | None = None, owner_user_id: int | None = None,
                    *, skill_ref: str | None = None) -> bool:
    import shutil

    skill = get_skill(skill_id, project_path, extra_paths=extra_paths,
                      owner_user_id=owner_user_id, skill_ref=skill_ref)
    if not skill:
        return False
    pkg = skill.get('package_dir') or ''
    check = _rb.call('skills_registry_check_uninstall', {
        'package_dir': pkg,
        'allowed_dirs': [d for d, _ in _skill_scan_dirs(project_path, extra_paths, owner_user_id)],
    })
    if not check['ok']:
        logger.warning('[Skills] uninstall refused (%s): %s', check.get('reason'), pkg)
        return False
    shutil.rmtree(pkg)
    try:
        from lib.skills.env import clear_skill_env
        clear_skill_env(skill_id, owner_user_id=owner_user_id)
    except Exception as e:
        logger.warning('[Skills] vault cleanup for %s failed: %s', skill_id, e)
    _invalidate_skills_cache()
    logger.info('[Skills] uninstalled skill package %s (%s)', skill_id, pkg)
    return True


def set_skill_scope(skill_id: str, scope: str, project_path: str | None = None,
                    extra_paths: list[str] | None = None, owner_user_id: int | None = None,
                    *, skill_ref: str | None = None,
                    target_project_path: str | None = None) -> dict | None:
    import shutil
    from lib.memory.storage import _memory_from_file
    from lib.skills.installer import _install_root_lock
    from lib.skills.paths import resolve_skill_install_dir

    if scope not in ('project', 'global'):
        raise BadRequest(f'Invalid scope: {scope!r}', field='scope')
    skill = get_skill(skill_id, project_path, extra_paths=extra_paths,
                      owner_user_id=owner_user_id, skill_ref=skill_ref)
    if not skill:
        return None
    src, eff_project = skill.get('package_dir') or '', target_project_path or project_path
    dst_root = resolve_skill_install_dir(scope, eff_project, owner_user_id=owner_user_id)
    checked = _rb.call('skills_registry_check_scope_move', {
        'scope': scope, 'skill_id': skill_id, 'src': src,
        'dst_root': dst_root, 'target_project_path': eff_project,
    })
    os.makedirs(dst_root, exist_ok=True)
    if checked['same_path']:
        return skill
    dst = checked['dst']
    with _install_root_lock(dst_root):
        if os.path.lexists(dst):
            raise BadRequest(f'{skill_id} already exists in {scope} scope', field='scope')
        shutil.move(src, dst)
    _invalidate_skills_cache()
    logger.info('[Skills] moved %s: %s → %s scope', skill_id, skill.get('scope'), scope)
    updated = _memory_from_file(os.path.join(dst, 'SKILL.md'), scope=scope,
                                package_dir=dst, memory_id_override=skill_id)
    return _refresh_eligibility([updated], owner_user_id)[0] if updated else None


def set_skill_enabled(skill_id: str, enabled: bool | None = None, project_path: str | None = None,
                      extra_paths: list[str] | None = None, owner_user_id: int | None = None,
                      *, skill_ref: str | None = None) -> dict | None:
    from lib.json_store import locked_path, write_text_atomic
    from lib.memory.storage import _memory_from_file

    skill = get_skill(skill_id, project_path, extra_paths=extra_paths,
                      owner_user_id=owner_user_id, skill_ref=skill_ref)
    if not skill:
        return None
    next_enabled = not skill.get('enabled', True) if enabled is None else bool(enabled)
    filepath = skill['filepath']
    with locked_path(filepath):
        patched = str(_rb.call('skills_registry_patch_enabled', {
            'filepath': filepath, 'skill_id': skill_id, 'next_enabled': next_enabled}))
        write_text_atomic(filepath, patched)
    _invalidate_skills_cache()
    updated = _memory_from_file(filepath, scope=skill.get('scope', 'project'),
                                package_dir=skill.get('package_dir') or None,
                                memory_id_override=skill_id, owner_user_id=owner_user_id)
    return _refresh_eligibility([updated], owner_user_id)[0] if updated else None
