"""Validate and atomically install user-owned skill packages (Rust-backed)."""

from __future__ import annotations

from contextlib import contextmanager
import os
import shutil
import stat
import tempfile
import threading
from typing import Any

from lib.knowledge import _rust_bridge as _rb
from lib.log import audit_log, get_logger
from lib.memory.storage import _make_memory_id, _memory_from_file
from lib.skills.paths import resolve_skill_install_dir

logger = get_logger(__name__)

__all__ = ['InstallerError', 'canonical_skill_content_sha256',
           'validated_skill_package_seal', 'stage_skill_snapshot_package',
           'install_skill_package']

_MAX_BYTES = 25 * 1024 * 1024
_INSTALL_LOCK = threading.RLock()


class InstallerError(Exception):
    """The package failed a bounded validation or atomic-install contract."""


def _validate_skill_md(path: str) -> dict[str, Any]:
    return dict(_rb.call('skills_installer_validate_skill_md', {'path': path}))


def canonical_skill_content_sha256(skill_root: str) -> str:
    return str(_rb.call('skills_installer_canonical_sha256',
                        {'skill_root': skill_root, 'max_bytes': _MAX_BYTES}))


def validated_skill_package_seal(skill_root: str) -> dict[str, Any]:
    return dict(_rb.call('skills_installer_validated_seal',
                         {'skill_root': skill_root, 'max_bytes': _MAX_BYTES}))


@contextmanager
def _install_root_lock(target_root: str):
    """Serialize name selection and activation across threads and processes."""
    os.makedirs(target_root, exist_ok=True)
    with _INSTALL_LOCK, open(os.path.join(target_root, '.install.lock'), 'a+b') as handle:
        try:
            import fcntl
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
        except (ImportError, OSError):
            fcntl = None
        try:
            yield
        finally:
            if fcntl is not None:
                try:
                    fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
                except OSError:
                    pass


@contextmanager
def stage_skill_snapshot_package(archive_bytes: bytes, *, parent_directory: str, owner_user_id: int):
    """Yield complete validated bytes in a private, disposable snapshot stage."""
    from lib.identity import require_user_id

    owner = require_user_id(owner_user_id, context='skill snapshot staging')
    if not hasattr(os, 'getuid') or not os.path.isabs(parent_directory):
        raise InstallerError('Snapshot staging requires an absolute owned filesystem parent')
    if not isinstance(archive_bytes, bytes) or len(archive_bytes) > _MAX_BYTES:
        raise InstallerError('Snapshot archive must be bounded ZIP bytes')
    parent = os.path.realpath(parent_directory)
    ps = os.stat(parent)
    if not stat.S_ISDIR(ps.st_mode) or stat.S_IMODE(ps.st_mode) & 0o077 or ps.st_uid != os.getuid():
        raise InstallerError('Snapshot staging requires an owned private parent')
    with tempfile.TemporaryDirectory(prefix='tofu-skill-snapshot-', dir=parent) as temporary:
        archive_path = os.path.join(temporary, 'archive.zip')
        with open(archive_path, 'wb') as stream:
            stream.write(archive_bytes)
        staged = _rb.call('skills_installer_stage_snapshot', {
            'archive_path': archive_path, 'extract_dir': os.path.join(temporary, 'extracted'),
            'parent_directory': parent, 'current_uid': os.getuid(), 'max_bytes': _MAX_BYTES,
        })
        try:
            os.unlink(archive_path)
        except OSError:
            pass
        yield {'root': staged['root'], 'owner_user_id': owner, 'metadata': staged['metadata'],
               'seal': staged['seal'], 'scripts_executed': False}


def install_skill_package(
    source: str | bytes, *, scope: str = 'global', project_path: str | None = None,
    owner_user_id: int | None = None, overwrite: bool = False,
    original_filename: str | None = None, catalog_id: str | None = None,
    subdir: str | None = None, expected_content_sha256: str | None = None,
    source_revision: str | None = None,
    expected_file_manifest: dict[str, dict[str, Any]] | None = None,
    ignored_archive_paths: set[str] | frozenset[str] | None = None,
    source_registry: str | None = None, source_url: str | None = None,
    exclude_source_origin_markers: bool = False,
) -> dict[str, Any]:
    """Validate, verify, stage, and atomically activate one skill package."""
    label = original_filename or (os.path.basename(source) if isinstance(source, str) else '<uploaded>')
    logger.info('[SkillInstaller] validating %s (scope=%s)', label, scope)

    with tempfile.TemporaryDirectory(prefix='tofu-skill-') as temporary:
        if isinstance(source, (bytes, bytearray)):
            source_kind, source_path = 'bytes', os.path.join(temporary, 'source.zip')
            with open(source_path, 'wb') as stream:
                stream.write(source)
        elif isinstance(source, str) and os.path.isdir(source):
            source_kind, source_path = 'dir', source
        elif isinstance(source, str) and os.path.isfile(source):
            source_kind, source_path = 'file', source
        else:
            source_kind, source_path = 'invalid', str(source)

        prepared = _rb.call('skills_installer_prepare', {
            'scope': scope, 'source_kind': source_kind, 'source_path': source_path,
            'extract_dir': os.path.join(temporary, 'extracted'), 'catalog_id': catalog_id,
            'subdir': subdir, 'expected_content_sha256': expected_content_sha256,
            'source_revision': source_revision, 'expected_file_manifest': expected_file_manifest,
            'ignored_archive_paths': list(ignored_archive_paths or ()),
            'source_registry': source_registry, 'source_url': source_url,
            'exclude_source_origin_markers': bool(exclude_source_origin_markers),
            'max_bytes': _MAX_BYTES,
        }, sanitize=True)

        content_sha256 = prepared['content_sha256']
        target_root = resolve_skill_install_dir(scope, project_path, owner_user_id=owner_user_id)
        with _install_root_lock(target_root):
            info = _rb.call('skills_installer_stage', {
                'skill_root': prepared['skill_root'], 'target_root': target_root,
                'skill_id': prepared['skill_id'], 'content_sha256': content_sha256,
                'overwrite': bool(overwrite), 'catalog_id': prepared['catalog_id'],
                'source_revision': prepared['source_revision'],
                'source_registry': prepared['source_registry'],
                'source_url': prepared['source_url'], 'owner_user_id': owner_user_id,
                'max_bytes': _MAX_BYTES,
            })
            target_id, target, stage, backup, replaced = (
                info['target_id'], info['target'], info['stage'], info['backup'], bool(info['replaced']))
            try:
                if not _memory_from_file(os.path.join(stage, 'SKILL.md'), scope=scope,
                                         package_dir=stage, memory_id_override=target_id,
                                         owner_user_id=owner_user_id):
                    raise InstallerError('Staged SKILL.md could not be loaded')
                _rb.call('skills_installer_swap', {
                    'stage': stage, 'target': target, 'backup': backup, 'replaced': replaced})
                memory = _memory_from_file(os.path.join(target, 'SKILL.md'), scope=scope,
                                           package_dir=target, memory_id_override=target_id,
                                           owner_user_id=owner_user_id)
                if not memory:
                    _rb.call('skills_installer_rollback', {
                        'target': target, 'backup': backup, 'replaced': replaced})
                    raise InstallerError('Activated SKILL.md could not be loaded')
                if os.path.isdir(backup):
                    try:
                        shutil.rmtree(backup)
                    except OSError as exc:
                        logger.warning('[SkillInstaller] installed %s but retained backup %s: %s',
                                       target_id, backup, exc)
                skill_id = target_id
            finally:
                if stage and os.path.isdir(stage):
                    shutil.rmtree(stage)

        try:
            from lib.skills.registry import _invalidate_skills_cache
            _invalidate_skills_cache()
        except Exception as exc:
            logger.debug('[SkillInstaller] cache invalidation skipped: %s', exc)
        install_hints = list(_rb.call('skills_installer_detect_hints', {'skill_root': target}))
        audit_log(
            'skill_install', skill_id=skill_id, scope=scope, owner_user_id=owner_user_id,
            catalog_id=prepared['catalog_id'] or '', source_revision=prepared['source_revision'] or '',
            source_registry=prepared['source_registry'] or '', content_sha256=content_sha256,
            replaced=replaced, scripts_executed=False,
            install_hints=[hint['file'] for hint in install_hints])
        logger.info('[SkillInstaller] installed %s digest=%s', skill_id, content_sha256[:16])
        return {
            'memory': memory, 'install_hints': install_hints, 'replaced': replaced,
            'catalog_id': prepared['catalog_id'] or '',
            'source_revision': prepared['source_revision'] or '',
            'source_registry': prepared['source_registry'] or '',
            'source_url': prepared['source_url'] or '',
            'content_sha256': content_sha256, 'scripts_executed': False,
        }
