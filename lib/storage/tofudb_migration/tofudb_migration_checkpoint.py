"""Durable, identity-bound progress for the explicit Tofu-DB migration owner.

Binding, canonical envelope hashing, entry validation, and monotonic progress
transitions run in pure Rust (`packages/tofu-storage-ops`). OS file locking and
atomic durable publication remain thin Python wrappers.
"""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import stat
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_tofudb_migration import (
    CHECKPOINT_FORMAT,
    MAX_CHECKPOINT_BYTES,
    MAX_CURSOR_BYTES,
    MAX_DOMAINS,
    MAX_KEY_COLUMNS,
)
from lib.storage.tofudb_migration.durability import write_json_durable


class MigrationCheckpointError(ValueError):
    """Invalid, mismatched, unavailable or unverified migration progress."""


def _map_ckpt_error(
    error_type: str, message: str, code: str | None, details: Any
) -> Exception | None:
    if error_type == 'MigrationCheckpointError':
        return MigrationCheckpointError(message)
    return None


def _limits() -> dict[str, Any]:
    return {
        'format': CHECKPOINT_FORMAT,
        'max_checkpoint_bytes': MAX_CHECKPOINT_BYTES,
        'max_cursor_bytes': MAX_CURSOR_BYTES,
        'max_domains': MAX_DOMAINS,
        'max_key_columns': MAX_KEY_COLUMNS,
    }


@dataclass(frozen=True, slots=True)
class MigrationBinding:
    source_sha256: str
    source_schema_version: int
    target_authority_uuid: str
    plan_sha256: str

    def document(self) -> dict[str, Any]:
        return {
            'sourceSha256': self.source_sha256,
            'sourceSchemaVersion': self.source_schema_version,
            'targetAuthorityUuid': self.target_authority_uuid,
            'planSha256': self.plan_sha256,
        }

    def __post_init__(self) -> None:
        if not isinstance(self.target_authority_uuid, str):
            raise MigrationCheckpointError('invalid target authority identity')
        _ops_call(
            'migration.checkpoint.validate_binding',
            {
                'source_sha256': self.source_sha256,
                'source_schema_version': (
                    self.source_schema_version
                    if type(self.source_schema_version) is int
                    else None
                ),
                'target_authority_uuid': self.target_authority_uuid,
                'plan_sha256': self.plan_sha256,
            },
            error_mapper=_map_ckpt_error,
        )


def _unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise MigrationCheckpointError('duplicate migration state field')
        result[key] = value
    return result


def _regular(path: Path) -> os.stat_result:
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1:
        raise MigrationCheckpointError('migration state must be a private regular file')
    return metadata


class MigrationCheckpoint:
    """One exclusively locked progress file; reopen after any publish failure."""

    def __init__(self, path: Path, binding: MigrationBinding):
        import fcntl

        self.path = Path(path)
        self.binding = binding
        self._lock_fd: int | None = None
        self._usable = False
        if not self.path.is_absolute() or not self.path.parent.is_dir():
            raise MigrationCheckpointError('checkpoint requires an absolute existing parent')
        lock_path = self.path.with_name(self.path.name + '.lock')
        descriptor = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        try:
            metadata = os.fstat(descriptor)
            if not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1:
                raise MigrationCheckpointError('migration lock must be a private regular file')
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self._lock_fd = descriptor
            self._domains: dict[str, dict[str, Any]] = {}
            if self.path.exists() or self.path.is_symlink():
                self._domains = self._read()
            replacement = self.path.with_name(self.path.name + '.new')
            if replacement.exists() or replacement.is_symlink():
                if _regular(replacement).st_size > MAX_CHECKPOINT_BYTES:
                    raise MigrationCheckpointError('stale checkpoint temporary exceeds its bound')
                replacement.unlink()
            self._usable = True
            if not self.path.exists():
                self._publish({})
        except BaseException:
            self._lock_fd = None
            os.close(descriptor)
            raise

    def __enter__(self) -> MigrationCheckpoint:
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    def close(self) -> None:
        self._usable = False
        if self._lock_fd is not None:
            descriptor, self._lock_fd = self._lock_fd, None
            os.close(descriptor)

    def _require_usable(self) -> None:
        if not self._usable:
            raise MigrationCheckpointError('checkpoint is closed or requires reopen after failure')

    def _read(self) -> dict[str, dict[str, Any]]:
        if _regular(self.path).st_size > MAX_CHECKPOINT_BYTES:
            raise MigrationCheckpointError('checkpoint exceeds its byte bound')
        descriptor = os.open(self.path, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(descriptor, 'rb') as stream:
            raw = stream.read(MAX_CHECKPOINT_BYTES + 1)
        if len(raw) > MAX_CHECKPOINT_BYTES:
            raise MigrationCheckpointError('checkpoint exceeds its byte bound')
        try:
            envelope = json.loads(raw, object_pairs_hook=_unique_object)
        except (ValueError, UnicodeError, RecursionError) as exc:
            raise MigrationCheckpointError('checkpoint is unreadable') from exc
        return _ops_call(
            'migration.checkpoint.validate_envelope',
            {'envelope': envelope, 'binding': self.binding.document(), **_limits()},
            strict=True,
            error_mapper=_map_ckpt_error,
        )

    def domain(self, name: str) -> dict[str, Any] | None:
        self._require_usable()
        entry = self._domains.get(name)
        return None if entry is None else {**entry, 'cursor': list(entry['cursor'])}

    def record_verified_prefix(
        self, domain: str, *, cursor: list[str | int], source_rows: int,
        source_sha256: str, target_rows: int, target_sha256: str,
        complete: bool = False,
    ) -> None:
        self._require_usable()
        if type(complete) is not bool:
            raise MigrationCheckpointError('invalid migration domain progress')
        try:
            res = _ops_call(
                'migration.checkpoint.record_prefix',
                {
                    'domain': domain,
                    'cursor': cursor,
                    'source_rows': source_rows if type(source_rows) is int else None,
                    'source_sha256': source_sha256,
                    'target_rows': target_rows if type(target_rows) is int else None,
                    'target_sha256': target_sha256,
                    'complete': complete,
                    'domains': self._domains,
                    'binding': self.binding.document(),
                    **_limits(),
                },
                strict=True,
                error_mapper=_map_ckpt_error,
            )
        except MigrationCheckpointError:
            raise
        except (TypeError, ValueError, UnicodeEncodeError) as exc:
            raise MigrationCheckpointError('invalid migration resume cursor') from exc
        if not res['changed']:
            return
        self._write_envelope(res['envelope'], res['domains'])

    def _publish(self, domains: dict[str, dict[str, Any]]) -> None:
        envelope = _ops_call(
            'migration.checkpoint.plan_publish',
            {'domains': domains, 'binding': self.binding.document(), **_limits()},
            strict=True,
            error_mapper=_map_ckpt_error,
        )
        self._write_envelope(envelope, domains)

    def _write_envelope(
        self, envelope: dict[str, Any], domains: dict[str, dict[str, Any]]
    ) -> None:
        try:
            write_json_durable(self.path, envelope)
        except BaseException:
            self._usable = False
            raise
        self._domains = domains
