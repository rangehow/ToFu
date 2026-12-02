"""File-backed completed translations for one task's preview lifetime."""

from collections.abc import Mapping, MutableMapping
from contextlib import nullcontext
import os
import tempfile

from lib.knowledge import _rust_bridge

_call = _rust_bridge.call


def _tag(key):
    return ['i', key] if isinstance(key, int) and not isinstance(key, bool) else ['s', str(key)]


def _write_all(stream, raw, progress_err):
    view = memoryview(raw)
    while view:
        written = stream.write(view)
        if not written:
            raise OSError(progress_err)
        view = view[written:]


def _copy_ranges(src, entries, opener, incomplete_err, progress_err):
    replacement = opener(mode='w+b', buffering=0)
    offsets = []
    try:
        for offset, length in entries:
            offsets.append(replacement.tell())
            src.seek(offset)
            remaining = length
            while remaining:
                chunk = src.read(min(remaining, 65536))
                if not chunk:
                    raise OSError(incomplete_err)
                _write_all(replacement, chunk, progress_err)
                remaining -= len(chunk)
    except BaseException:
        replacement.close()
        raise
    return replacement, offsets


class CompletedTranslationCache:
    def __init__(self):
        self._file = None
        self._handle = _call('translate_completed_cache_new', {})['handle']
        self._gen = _rust_bridge.daemon_generation()

    def __del__(self):
        h = getattr(self, '_handle', None)
        if h is not None:
            _rust_bridge.queue_drop('translate_completed_cache_drop', {'handle': h}, getattr(self, '_gen', None))

    def view(self, field):
        _call('translate_completed_cache_validate_field', {'field': field})
        return _TextView(self, field)

    def _append(self, raw):
        if self._file is None:
            self._file = tempfile.TemporaryFile(mode='w+b', buffering=0)
        offset = self._file.seek(0, 2)
        try:
            _write_all(self._file, raw, 'translation cache write made no progress')
        except BaseException:
            _call('translate_completed_cache_set_stored_bytes', {'handle': self._handle, 'stored_bytes': self._file.seek(0, 2)})
            raise
        return offset, self._file.seek(0, 2)

    def put_pair(self, key, original, translation):
        src, dst = original.encode('utf-8'), translation.encode('utf-8')
        offset, stored = self._append(src + dst)
        self._try_reclaim(_call('translate_completed_cache_put_pair', {
            'handle': self._handle, 'key': _tag(key), 'orig_offset': offset, 'orig_len': len(src),
            'trans_offset': offset + len(src), 'trans_len': len(dst), 'stored_bytes': stored,
        }))

    def _set(self, field, key, text):
        raw = text.encode('utf-8')
        offset, stored = self._append(raw)
        self._try_reclaim(_call('translate_completed_cache_set', {
            'handle': self._handle, 'field': field, 'key': _tag(key),
            'offset': offset, 'length': len(raw), 'stored_bytes': stored,
        }))

    def _read(self, field, key):
        offset, length = _call('translate_completed_cache_get_range', {'handle': self._handle, 'field': field, 'key': _tag(key)})
        self._file.seek(offset)
        raw = self._file.read(length)
        if len(raw) != length:
            raise OSError('translation cache ended before its owned range')
        return raw.decode('utf-8')

    def _delete(self, field, key):
        self._try_reclaim(_call('translate_completed_cache_delete', {'handle': self._handle, 'field': field, 'key': _tag(key)}))

    def _clear_field(self, field):
        self._try_reclaim(_call('translate_completed_cache_clear_field', {'handle': self._handle, 'field': field}))

    def _try_reclaim(self, plan):
        try:
            self._reclaim(plan)
        except OSError:
            from lib.log import get_logger
            get_logger(__name__).warning('[IncTranslate] completed cache reclamation deferred')

    def _reclaim(self, plan):
        action = plan['action']
        if action == 'none' or self._file is None:
            return
        if action == 'close':
            self._file.close()
            self._file = None
            return
        replacement, offsets = _copy_ranges(
            self._file, plan['entries'], tempfile.TemporaryFile,
            'translation cache reclamation found an incomplete range',
            'translation cache reclamation made no progress',
        )
        _call('translate_completed_cache_commit_reclaim', {'handle': self._handle, 'offsets': offsets})
        prev = self._file
        self._file = replacement
        prev.close()

    def freeze(self, *, read_lock=None):
        """Pin immutable ranges and their file until a borrowed commit returns."""
        res = _call('translate_completed_cache_freeze', {'handle': self._handle})
        gen, file = _rust_bridge.daemon_generation(), None
        if res['has_entries']:
            fd = os.dup(self._file.fileno())
            try:
                file = os.fdopen(fd, 'rb', buffering=0)
            except BaseException:
                os.close(fd)
                _rust_bridge.queue_drop('translate_completed_cache_drop_frozen', {'handle': res['handle']}, gen)
                raise
        return _FrozenCache(file, res['handle'], gen, read_lock)

    def clear(self):
        self._reclaim(_call('translate_completed_cache_clear', {'handle': self._handle}))

    def snapshot(self):
        return _call('translate_completed_cache_snapshot', {'handle': self._handle})


class _BaseTextView:
    _prefix: str = ''

    def __init__(self, owner, field):
        self._owner, self._field = owner, field

    def __getitem__(self, key):
        return self._owner._read(self._field, key)

    def __contains__(self, key):
        return bool(_call(f'{self._prefix}contains', {'handle': self._owner._handle, 'field': self._field, 'key': _tag(key)}))

    def __iter__(self):
        return (pair[1] for pair in _call(f'{self._prefix}keys', {'handle': self._owner._handle, 'field': self._field}))

    def __len__(self):
        return int(_call(f'{self._prefix}len', {'handle': self._owner._handle, 'field': self._field}))


class _TextView(_BaseTextView, MutableMapping):
    _prefix = 'translate_completed_cache_'

    def __setitem__(self, key, value):
        self._owner._set(self._field, key, value)

    def __delitem__(self, key):
        self._owner._delete(self._field, key)

    def clear(self):
        self._owner._clear_field(self._field)


class _FrozenTextView(_BaseTextView, Mapping):
    _prefix = 'translate_completed_cache_frozen_'


class _FrozenCache:
    """Immutable metadata plus one pinned file; contains no decoded body cache."""

    def __init__(self, file, handle, gen, read_lock):
        self._file, self._handle, self._gen, self._read_lock = file, handle, gen, read_lock
        self.originals = _FrozenTextView(self, 'originals')
        self.translations = _FrozenTextView(self, 'translations')

    def __del__(self):
        h = getattr(self, '_handle', None)
        if h is not None:
            _rust_bridge.queue_drop('translate_completed_cache_drop_frozen', {'handle': h}, getattr(self, '_gen', None))

    def close(self):
        if self._file is not None:
            self._file.close()
            self._file = None
        _call('translate_completed_cache_frozen_clear', {'handle': self._handle})

    def _read(self, field, key):
        offset, length = _call('translate_completed_cache_frozen_get_range', {'handle': self._handle, 'field': field, 'key': _tag(key)})
        pread = getattr(os, 'pread', None)
        if pread is not None:
            pieces, remaining = [], length
            while remaining:
                raw = pread(self._file.fileno(), remaining, offset)
                if not raw:
                    raise OSError('translation snapshot ended before its pinned range')
                pieces.append(raw)
                offset += len(raw)
                remaining -= len(raw)
            return b''.join(pieces).decode('utf-8')
        with self._read_lock if self._read_lock is not None else nullcontext():
            self._file.seek(offset)
            raw = self._file.read(length)
        if len(raw) != length:
            raise OSError('translation snapshot ended before its pinned range')
        return raw.decode('utf-8')
