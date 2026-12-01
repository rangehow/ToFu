"""lib/memory/storage/_dirs.py — path resolution, per-root migrations, shared latches."""

import os
import shutil
import tempfile
import threading

from lib.json_store import atomic_output_path
from lib.log import get_logger
from lib.memory import _rust_bridge as _rb

logger = get_logger(__name__)

GLOBAL_MEMORY_SUBDIR = os.path.join('.tofu', 'skills', 'global')
PROJECT_MEMORY_SUBDIR = os.path.join('.tofu', 'memories')
LEGACY_PROJECT_MEMORY_SUBDIR = os.path.join('.tofu', 'skills')
PROJECT_SKILLS_SUBDIR = os.path.join('.tofu', 'skills')
MIN_DESCRIPTION_LENGTH = 20
GLOBAL_MEMORY_DIR = None

_PROJECT_ROOT = os.path.dirname(os.path.dirname(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
SERVER_GLOBAL_MEMORY_SUBPATH = os.path.join('memories', 'global')
SERVER_GLOBAL_SKILLS_SUBPATH = os.path.join('skills', 'global')

_migration_lock = threading.Lock()
_migrated_roots: set = set()
_server_store_migrated: bool = False


def _ensure_dir(dirpath):
    os.makedirs(dirpath, exist_ok=True)


def _server_data_dir():
    try:
        from lib.runtime.runtime_paths import data_root
        return data_root()
    except Exception as e:  # pragma: no cover — defensive
        logger.warning('[Memory] runtime_paths.data_root() unavailable, '
                       'falling back to in-tree data/: %s', e)
        return os.environ.get('TOFU_DATA_DIR') or os.path.join(_PROJECT_ROOT, 'data')


def _server_global_memory_dir():
    return os.path.join(_server_data_dir(), SERVER_GLOBAL_MEMORY_SUBPATH)


def _server_global_skills_dir():
    return os.path.join(_server_data_dir(), SERVER_GLOBAL_SKILLS_SUBPATH)


def _get_global_memory_dir(project_path):
    return os.path.join(project_path, GLOBAL_MEMORY_SUBDIR) if project_path else None


def resolve_target_dir(scope, project_path):
    if scope == 'global':
        target = _server_global_memory_dir()
        _ensure_dir(target)
        return target
    if not project_path:
        raise ValueError('project_path required for project-scoped memory storage')
    return os.path.join(project_path, PROJECT_MEMORY_SUBDIR)


def resolve_skills_dir(scope, project_path):
    if scope == 'global':
        target = _server_global_skills_dir()
        _ensure_dir(target)
        return target
    if not project_path:
        raise ValueError('project_path required for project-scoped skill storage')
    return os.path.join(project_path, PROJECT_SKILLS_SUBDIR)


def _iter_roots(project_path, extra_paths):
    return _rb.call('storage', {
        'action': 'iter_roots',
        'project_path': project_path or None,
        'extra_paths': [p for p in (extra_paths or []) if isinstance(p, str)],
    })


def _iter_memory_store_dirs(project_path, extra_paths=None):
    rows = _rb.call('storage', {
        'action': 'iter_store_dirs',
        'server_global_skills_dir': _server_global_skills_dir(),
        'server_global_memory_dir': _server_global_memory_dir(),
        'project_path': project_path or None,
        'extra_paths': [p for p in (extra_paths or []) if isinstance(p, str)],
    })
    for directory, store_scope in rows:
        yield directory, store_scope


def _migrate_one_root_globals(root):
    legacy_dir = _get_global_memory_dir(root)
    if not legacy_dir or not os.path.isdir(legacy_dir):
        return
    server_dir = _server_global_memory_dir()
    _ensure_dir(server_dir)
    for entry in sorted(os.listdir(legacy_dir)):
        if entry.startswith('.'):
            continue
        src = os.path.join(legacy_dir, entry)
        if os.path.isfile(src) and entry.endswith('.md'):
            dst = os.path.join(server_dir, entry)
            if os.path.exists(dst) or os.path.isdir(os.path.splitext(dst)[0]):
                continue
            with atomic_output_path(dst) as staging:
                shutil.copy2(src, staging)
            logger.info('[Memory] migrated legacy global memory %s → %s', entry, server_dir)
        elif os.path.isdir(src) and os.path.isfile(os.path.join(src, 'SKILL.md')):
            skills_dir = _server_global_skills_dir()
            _ensure_dir(skills_dir)
            dst = os.path.join(skills_dir, entry)
            if os.path.exists(dst):
                continue
            staging = tempfile.mkdtemp(prefix='.migrating-', dir=skills_dir)
            try:
                shutil.copytree(src, staging, dirs_exist_ok=True)
                os.rename(staging, dst)
            except BaseException:
                shutil.rmtree(staging, ignore_errors=True)
                raise
            logger.info('[Memory] migrated legacy global skill package %s → %s', entry, skills_dir)


def _migrate_project_flat_memories(root):
    legacy_dir = os.path.join(root, LEGACY_PROJECT_MEMORY_SUBDIR)
    if not os.path.isdir(legacy_dir):
        return
    target_dir = os.path.join(root, PROJECT_MEMORY_SUBDIR)
    for entry in sorted(os.listdir(legacy_dir)):
        if entry.startswith('.') or not entry.endswith('.md'):
            continue
        src = os.path.join(legacy_dir, entry)
        if not os.path.isfile(src):
            continue
        dst = os.path.join(target_dir, entry)
        if os.path.exists(dst):
            logger.warning('[Memory] split-migration collision: %s exists in both %s and %s — keeping both (new location wins)',
                           entry, legacy_dir, target_dir)
            continue
        try:
            _ensure_dir(target_dir)
            shutil.move(src, dst)
            logger.info('[Memory] split-migrated project memory %s → %s', entry, target_dir)
        except OSError as e:
            logger.warning('[Memory] split-migration failed for %s: %s (left in legacy location, still readable)', src, e)


def _migrate_server_store_packages():
    mem_dir = _server_global_memory_dir()
    try:
        with os.scandir(mem_dir) as entries:
            packages = sorted(entry.name for entry in entries
                              if not entry.name.startswith('.') and entry.is_dir())
    except (FileNotFoundError, NotADirectoryError):
        return
    for entry in packages:
        src = os.path.join(mem_dir, entry)
        if not os.path.isfile(os.path.join(src, 'SKILL.md')):
            continue
        skills_dir = _server_global_skills_dir()
        dst = os.path.join(skills_dir, entry)
        if os.path.exists(dst):
            logger.warning('[Memory] split-migration collision: package %s exists in both server stores — keeping both (skills store wins)', entry)
            continue
        try:
            _ensure_dir(skills_dir)
            shutil.move(src, dst)
            logger.info('[Memory] split-migrated global skill package %s → %s', entry, skills_dir)
        except OSError as e:
            logger.warning('[Memory] split-migration failed for package %s: %s (left in memory store, still readable)', src, e)


def run_storage_migrations(project_path, extra_paths=None):
    global _server_store_migrated
    roots = _iter_roots(project_path, extra_paths)
    if _server_store_migrated and all(root in _migrated_roots for root in roots):
        return
    with _migration_lock:
        for root in roots:
            if root in _migrated_roots:
                continue
            try:
                _migrate_one_root_globals(root)
                _migrate_project_flat_memories(root)
            except Exception as e:
                logger.warning('[Memory] storage migration failed for %s: %s', root, e)
            _migrated_roots.add(root)
        if not _server_store_migrated:
            try:
                _migrate_server_store_packages()
            except Exception as e:
                logger.warning('[Memory] server-store package migration failed: %s', e)
            _server_store_migrated = True
