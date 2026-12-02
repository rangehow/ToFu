"""lib/memory/storage/_dirs.py — path resolution, per-root migrations, shared latches (Rust-backed)."""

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

_PROJECT_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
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
        logger.warning('[Memory] runtime_paths.data_root() unavailable, falling back to in-tree data/: %s', e)
        return os.environ.get('TOFU_DATA_DIR') or os.path.join(_PROJECT_ROOT, 'data')


def _server_global_memory_dir():
    return os.path.join(_server_data_dir(), SERVER_GLOBAL_MEMORY_SUBPATH)


def _server_global_skills_dir():
    return os.path.join(_server_data_dir(), SERVER_GLOBAL_SKILLS_SUBPATH)


def _get_global_memory_dir(project_path):
    return os.path.join(project_path, GLOBAL_MEMORY_SUBDIR) if project_path else None


def resolve_target_dir(scope, project_path):
    return _rb.call('storage', {
        'action': 'resolve_storage_dir', 'scope': scope, 'kind': 'memory',
        'server_dir': _server_global_memory_dir(), 'project_path': project_path or None,
    })


def resolve_skills_dir(scope, project_path):
    return _rb.call('storage', {
        'action': 'resolve_storage_dir', 'scope': scope, 'kind': 'skills',
        'server_dir': _server_global_skills_dir(), 'project_path': project_path or None,
    })


def _iter_roots(project_path, extra_paths):
    return _rb.call('storage', {
        'action': 'iter_roots', 'project_path': project_path or None,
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


def _emit_logs(entries):
    for row in entries:
        getattr(logger, row.get('level', 'info'))('%s', row.get('message', ''))


def _migrate_one_root_globals(root):
    legacy_dir = _get_global_memory_dir(root)
    if not legacy_dir or not os.path.isdir(legacy_dir):
        return
    server_dir = _server_global_memory_dir()
    _ensure_dir(server_dir)
    for entry in sorted(e for e in os.listdir(legacy_dir) if not e.startswith('.')):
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
    _emit_logs(_rb.call('storage', {'action': 'migrate_project_flat_memories', 'root': root}))


def _migrate_server_store_packages():
    _emit_logs(_rb.call('storage', {
        'action': 'migrate_server_store_packages',
        'mem_dir': _server_global_memory_dir(), 'skills_dir': _server_global_skills_dir(),
    }))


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
