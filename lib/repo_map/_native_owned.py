"""Explicit task/runtime native image ownership and canonical task cancellation."""
from contextlib import contextmanager, nullcontext
import os
import sys
from threading import Condition, Event, Lock, get_ident

from lib.identity import require_user_id
from .outline import _call
from ._native_stream import DiscoveryCancelled, NativeStreamScanner, _StreamImage, _finish_cleanup


class _Cancellation:
    def __init__(self, *events):
        self._events = events

    def is_set(self):
        return any(ev is not None and ev.is_set() for ev in self._events)


class _ImageLifetime:
    def __init__(self, binary, expected_sha256, image_factory=None):
        self.binary, self.expected_sha256, self._image_factory, self._closing, self._condition, self._image_lock = binary, expected_sha256, image_factory, Event(), Condition(), Lock()
        self._image, self._image_bytes, self._active_calls, self._disposing, self._closed = None, 0, {}, False, False

    def _image_for_active_call(self):
        with self._image_lock:
            if self._image is None:
                self._image = self._image_factory() if self._image_factory is not None else _StreamImage(self.binary, self.expected_sha256)
            if self._image_bytes == 0:
                with self._condition:
                    self._image_bytes = os.fstat(self._image._image.fileno()).st_size
            return self._image

    @contextmanager
    def _active_call(self):
        lease = object()
        try:
            with self._condition:
                if self._closing.is_set() or self._closed:
                    raise RuntimeError('native repository execution is closed')
                self._active_calls[lease] = get_ident()
            yield
        finally:
            primary, interrupted = sys.exc_info()[1], None
            while True:
                try:
                    with self._condition:
                        self._active_calls.pop(lease, None)
                        self._condition.notify_all()
                    break
                except KeyboardInterrupt as error:
                    interrupted = error
            _finish_cleanup([interrupted] if interrupted is not None else (), primary, 'native scan lease retirement interrupted: ')

    def _close_image(self):
        errors = []
        with self._condition:
            if get_ident() in self._active_calls.values():
                raise RuntimeError('cannot close native execution from its active scan')
            self._closing.set()
            while self._active_calls or self._disposing:
                try:
                    self._condition.wait()
                except KeyboardInterrupt as error:
                    errors.append(error)
            if self._closed:
                return _finish_cleanup(errors, None, '')
            self._disposing = True
        try:
            if self._image is not None:
                self._image.__exit__(None, None, None)
        except BaseException as error:
            errors.append(error)
        finally:
            with self._condition:
                if self._image is None or self._image._image.closed:
                    self._image, self._image_bytes, self._closed = None, 0, True
                self._disposing = False
                self._condition.notify_all()
        if errors:
            _finish_cleanup(errors[1:], errors[0], 'native execution cleanup also raised: ')
            raise errors[0]

    def _bytes(self):
        with self._condition:
            return self._image_bytes

    def __enter__(self):
        return self

    def __exit__(self, _kind, primary, _traceback):
        try:
            self.close(self.owner) if hasattr(self, 'owner') else self.close()
        except BaseException as cleanup:
            _finish_cleanup([cleanup], primary, self._exit_note)


class RuntimeStreamImage(_ImageLifetime):
    _exit_note, retained_image_bytes, close = 'native runtime image close: ', _ImageLifetime._bytes, _ImageLifetime._close_image

    @classmethod
    def installed(cls):
        return cls(None, expected_sha256=None, image_factory=lambda: __import__('tofu_repo_kernel').open_stream_process())


class OwnedStreamScope(_ImageLifetime):
    _exit_note = 'native execution close: '
    calls, discovery_calls = property(lambda self: self._scanner.calls), property(lambda self: self._scanner.discovery_calls)

    def __init__(self, root, owner, binary, grammar_directory, *, expected_sha256, limits, cancellation=None, runtime_image=None, strict=True):
        is_rt = isinstance(runtime_image, RuntimeStreamImage)
        _call('rm_validate_owned_scope', {'strict_is_bool': type(strict) is bool, 'has_runtime': runtime_image is not None, 'runtime_valid_type': is_rt, 'has_binary': binary is not None, 'runtime_binary': os.fspath(runtime_image.binary) if is_rt and runtime_image.binary is not None else None, 'binary': os.fspath(binary) if binary is not None else None, 'runtime_sha256': runtime_image.expected_sha256 if is_rt else None, 'expected_sha256': expected_sha256})
        self.owner, self.root = require_user_id(owner, context='native repository execution owner'), os.path.abspath(os.fsdecode(root))
        super().__init__(binary, expected_sha256)
        self._runtime_image, self._task_cancellation = runtime_image, cancellation
        self._scanner = NativeStreamScanner(binary, grammar_directory, expected_sha256=expected_sha256, limits=limits, strict=strict, image_factory=lambda: nullcontext(self._image_for_active_call()))

    def _authorize(self, owner):
        if require_user_id(owner, context='native repository caller') != self.owner:
            raise PermissionError('native repository stream belongs to another owner')

    def retained_image_bytes(self, owner):
        self._authorize(owner)
        return self._bytes()

    def _image_for_active_call(self):
        return self._runtime_image._image_for_active_call() if self._runtime_image is not None else super()._image_for_active_call()

    def scan(self, owner, **options):
        self._authorize(owner)
        rt = self._runtime_image
        cancel = _Cancellation(self._closing, self._task_cancellation, options.pop('cancellation', None), rt._closing if rt is not None else None)
        with self._active_call(), rt._active_call() if rt is not None else nullcontext():
            result = self._scanner(self.root, cancellation=cancel, **options)
            with self._condition:
                if cancel.is_set():
                    raise DiscoveryCancelled('native repository execution cancelled before return')
            return result

    def close(self, owner):
        self._authorize(owner)
        try:
            self._close_image()
        finally:
            if self._closed:
                self._scanner._image_factory = None
