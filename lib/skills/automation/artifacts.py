"""Private complete skill artifacts, durably sealed before storage admission (Rust-backed)."""
import os
from pathlib import Path
import shutil
import tempfile

from lib.automations.errors import AutomationError
from lib.json_store import locked_path
from lib.skills.installer import validated_skill_package_seal

from .source_records import credential_scope


def _call(op, payload, *, sanitize=False):
    from lib.knowledge import _rust_bridge as _rb
    return _rb.call(op, payload, sanitize=sanitize)


def _directory(path, *, create=False):
    res = _call('skills_auto_artifact_check_dir', {
        'path': str(path), 'create': bool(create), 'current_uid': os.getuid()})
    if not res['ok']:
        raise AutomationError(res['code'], res['message'])


def _sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


class SkillArtifactStore:
    def __init__(self, root, *, maximum_package_bytes, reserved_free_bytes):
        self.root = Path(root)
        if not self.root.is_absolute() or self.root != self.root.resolve():
            raise ValueError('Artifact root must be an absolute canonical deployment path')
        if type(maximum_package_bytes) is not int or maximum_package_bytes <= 0:
            raise ValueError('Artifact byte budget must be explicit and positive')
        if type(reserved_free_bytes) is not int or reserved_free_bytes < 0:
            raise ValueError('Artifact free-space reservation must be explicit')
        _directory(self.root, create=True)
        _sync_directory(self.root.parent)
        self.maximum_package_bytes = maximum_package_bytes
        self.reserved_free_bytes = reserved_free_bytes

    def _scope(self, principal, *, create=False):
        owner = principal.require_owner(context='frozen skill artifact')
        scope = self.root / credential_scope(owner, principal.tenant_id)
        _directory(scope, create=create)
        if create:
            _sync_directory(self.root)
        return owner, scope

    def _read(self, principal, digest):
        owner, scope = self._scope(principal)
        res = _call('skills_auto_artifact_read_verified', {
            'scope_dir': str(scope), 'digest': digest, 'owner_id': owner,
            'tenant_id': principal.tenant_id, 'current_uid': os.getuid()}, sanitize=True)
        if not res['ok']:
            raise AutomationError(res['code'], res['message'])
        return Path(res['content_dir']), res['descriptor']

    def verified_root(self, principal, digest):
        principal.require_scope('skills:read')
        try:
            return self._read(principal, digest)[0]
        except OSError as exc:
            raise AutomationError('skills_artifact_integrity', 'Owned frozen package is unavailable') from exc

    def promote(self, principal, staged):
        principal.require_scope('skills:read')
        owner, scope = self._scope(principal, create=True)
        if staged['owner_user_id'] != owner:
            raise PermissionError('Staged skill package ownership differs')
        source = Path(staged['root'])
        seal = validated_skill_package_seal(str(source))
        if seal != staged['seal'] or seal['total_bytes'] > self.maximum_package_bytes:
            raise AutomationError('skills_artifact_integrity', 'Staged package seal or bound differs')
        digest, destination = seal['content_sha256'], scope / seal['content_sha256']
        with locked_path(scope / '.promotion'):
            if destination.exists() or destination.is_symlink():
                existing = self._read(principal, digest)[1]
                _sync_directory(destination)
                _sync_directory(scope)
                return existing
            if shutil.disk_usage(scope).free - seal['total_bytes'] < self.reserved_free_bytes:
                raise AutomationError('skills_artifact_capacity', 'Artifact volume headroom is insufficient')
            with tempfile.TemporaryDirectory(prefix='.staging-', dir=scope) as temporary:
                stage = Path(temporary)
                res = _call('skills_auto_artifact_stage_promotion', {
                    'source_dir': str(source), 'stage_dir': str(stage), 'seal': seal,
                    'owner_id': owner, 'tenant_id': principal.tenant_id, 'current_uid': os.getuid(),
                }, sanitize=True)
                if not res['ok']:
                    raise AutomationError(res['code'], res['message'])
                for directory in res['directories_to_sync']:
                    _sync_directory(Path(directory))
                _sync_directory(stage)
                if shutil.disk_usage(scope).free < self.reserved_free_bytes:
                    raise AutomationError('skills_artifact_capacity',
                                          'Artifact volume headroom changed during staging')
                os.rename(stage, destination)
                _sync_directory(scope)
                return res['descriptor']
