"""Complete write-ahead evidence for project file replacement.

Schema validation, relative path checks, RFC 7693 BLAKE2b-256 digests, and
applied/unpublished/conflict classification live in Rust (`undo_intents_core.rs`);
Python keeps descriptor-anchored reads and atomic intent directory operations.
"""
from contextlib import contextmanager
from functools import lru_cache
from pathlib import Path
import base64
import json
import os
import re
import stat
import sys
import uuid

from lib.project_mod import _rust_bridge
from lib.project_mod.snapshot_content import anchored_parent


class IntentError(OSError):
    """Recovery evidence is unavailable; publication must not proceed."""


@lru_cache(maxsize=1)
def contract():
    return json.loads((Path(__file__).resolve().parents[2]
                       / 'contracts/project_write_intent_v1.schema.json').read_text())


@lru_cache(maxsize=1)
def recovery_file_bytes():
    """Compatibility extent for callers; no launch-derived admission quota."""
    return sys.maxsize


def _limit(name):
    if name in ('originalBytes', 'postImageBytes', 'recordBytes'):
        return sys.maxsize
    return contract()['x-resource-limits'][name]


def _identity(metadata):
    return [metadata.st_dev, metadata.st_ino]


def validate_relative_path(value):
    """Validate a destination against the same contract used by prepared writes (Rust)."""
    try:
        return _rust_bridge.call('wi_validate_relative_path', {'value': value})
    except OSError as exc:
        raise IntentError(str(exc)) from exc


def _validate(record):
    try:
        _rust_bridge.call('wi_validate_record', {'record': record})
    except OSError as exc:
        raise IntentError(str(exc)) from exc
    return record


def _read_fingerprint(metadata):
    return (metadata.st_dev, metadata.st_ino, metadata.st_size, metadata.st_mtime_ns)


def _read_regular(parent, name):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | getattr(os, 'O_CLOEXEC', 0)
    descriptor = os.open(name, flags, dir_fd=parent)
    with os.fdopen(descriptor, 'rb') as handle:
        before = os.fstat(handle.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise IntentError('Recovery evidence is not a regular file')
        data = handle.read()
        after = os.fstat(handle.fileno())
    if len(data) != before.st_size or _read_fingerprint(before) != _read_fingerprint(after):
        raise IntentError('Recovery evidence changed while reading')
    current = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if _read_fingerprint(current) != _read_fingerprint(before):
        raise IntentError('Recovery path changed while reading')
    return data, before


def _digest(data):
    return _rust_bridge.call('wi_digest_b64', {
        'data_b64': base64.b64encode(data).decode('ascii'),
    })


def classify(record):
    """Return applied/unpublished/conflict, with no filesystem mutation (Rust)."""
    _validate(record)
    root = tuple(record['rootIdentity'])
    if os.path.realpath(record['basePath']) != record['rootPath']:
        return 'conflict'
    try:
        with anchored_parent(record['rootPath'], record['path'], root) as (parent, name):
            try:
                current, metadata = _read_regular(parent, name)
            except FileNotFoundError:
                current, metadata = None, None
            stage_b64 = None
            stage_ident = None
            try:
                staged, stage_meta = _read_regular(parent, record['stageName'])
                stage_b64 = base64.b64encode(staged).decode('ascii')
                stage_ident = _identity(stage_meta)
            except FileNotFoundError:
                pass
            result = _rust_bridge.call('wi_classify_decision', {
                'record': record,
                'current_b64': None if current is None else base64.b64encode(current).decode('ascii'),
                'current_identity': None if metadata is None else _identity(metadata),
                'stage_b64': stage_b64,
                'stage_identity': stage_ident,
            })
            with anchored_parent(record['rootPath'], record['path'], root) as (again, _):
                if _identity(os.fstat(again)) != _identity(os.fstat(parent)):
                    return 'conflict'
            return result
    except (OSError, ValueError, NotImplementedError):
        return 'conflict'


class IntentStore:
    """Operations require the enclosing intent_store context to remain open."""

    def __init__(self, directory, descriptor):
        self.directory = directory
        self.descriptor = descriptor

    def read(self):
        records = []
        descriptor = os.open(
            self.directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            with os.scandir(descriptor) as entries:
                for entry in entries:
                    if not entry.name.endswith('.json'):
                        continue
                    record = self._load(descriptor, entry.name)
                    if record is not None:
                        records.append(record)
        finally:
            os.close(descriptor)
        return records

    def reread(self, change_id):
        descriptor = os.open(
            self.directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            return self._load(descriptor, change_id + '.json')
        finally:
            os.close(descriptor)

    @staticmethod
    def _load(descriptor, name):
        while True:
            try:
                listed = os.stat(name, dir_fd=descriptor, follow_symlinks=False)
                data, _ = _read_regular(descriptor, name)
                break
            except FileNotFoundError:
                return None
            except IntentError:
                try:
                    current = os.stat(name, dir_fd=descriptor, follow_symlinks=False)
                except FileNotFoundError:
                    return None
                if _identity(current) == _identity(listed):
                    raise
        try:
            record = _validate(json.loads(data))
        except (ValueError, UnicodeError, RecursionError) as exc:
            raise IntentError('Unreadable write intent') from exc
        if name != record['changeId'] + '.json':
            raise IntentError('Write intent identity mismatch')
        return record

    def prepare(self, *, base_path, path, original, post_content, stage_name,
                conv_id=None, task_id=None, on_intent=None, change_id=None):
        from lib.project_mod.modifications import _atomic_json_write
        validate_relative_path(path)
        if original is not None and not isinstance(original, bytes):
            raise IntentError('Original must be exact bytes or explicit absence')
        self.read()
        base_path = os.path.abspath(base_path)
        root_path = os.path.realpath(base_path)
        root = os.stat(root_path, follow_symlinks=False)
        with anchored_parent(root_path, path, tuple(_identity(root))) as (parent, _):
            if not isinstance(stage_name, str) or not re.fullmatch(r'\.tofu_atomic_[0-9a-f]{32}', stage_name):
                raise IntentError('Invalid write stage name')
            staged, metadata = _read_regular(parent, stage_name)
            if staged != post_content:
                raise IntentError('Staged content differs from requested write')
            os.fsync(parent)
        record = _validate({
            'version': 1, 'state': 'prepared', 'changeId': change_id or uuid.uuid4().hex, 'basePath': base_path,
            'path': path, 'rootPath': root_path, 'stageName': stage_name, 'rootIdentity': _identity(root),
            'stagedIdentity': _identity(metadata),
            'original': None if original is None else base64.b64encode(original).decode('ascii'),
            'postBytes': len(post_content), 'postDigest': _digest(post_content),
            'convId': conv_id, 'taskId': task_id,
        })
        if classify(record) != 'unpublished':
            raise IntentError('Original file changed before write preparation')
        if on_intent is not None:
            on_intent(dict(record))
        _atomic_json_write(os.path.join(self.directory, record['changeId'] + '.json'), record)
        return record

    def abort(self, record):
        from lib.project_mod.modifications import _atomic_json_write
        aborted = _validate({**record, 'state': 'aborted'})
        _atomic_json_write(os.path.join(self.directory, record['changeId'] + '.json'), aborted)
        return aborted

    def discard_aborted(self, record):
        _validate(record)
        if record['state'] != 'aborted':
            raise IntentError('Write intent has not been aborted')
        with anchored_parent(record['rootPath'], record['path'], tuple(record['rootIdentity'])) as (parent, _):
            try:
                data, metadata = _read_regular(parent, record['stageName'])
            except FileNotFoundError:
                pass
            else:
                if (_identity(metadata) != record['stagedIdentity']
                        or len(data) != record['postBytes'] or _digest(data) != record['postDigest']):
                    raise IntentError('Aborted write stage changed; preserving evidence')
                os.unlink(record['stageName'], dir_fd=parent)
            os.fsync(parent)
        self.acknowledge(record)

    def acknowledge(self, record):
        _validate(record)
        os.unlink(record['changeId'] + '.json', dir_fd=self.descriptor)
        os.fsync(self.descriptor)


@contextmanager
def intent_store(session_dir):
    from lib.project_mod.modifications import _ensure_durable_session_directory
    directory = os.path.join(session_dir, 'write-intents-v1')
    _ensure_durable_session_directory(directory)
    parent = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        yield IntentStore(directory, parent)
    finally:
        os.close(parent)
