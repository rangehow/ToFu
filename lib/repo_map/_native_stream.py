"""Explicit native discovery/read/extraction with directly joined producers."""
import os
from pathlib import Path
import selectors
import subprocess
import sys
from threading import Lock
import time

from lib.log import get_logger
from lib.repo_map import outline
from tofu_repo_kernel._discovery import DiscoveryError, validate_request
from tofu_repo_kernel._process_discovery import DiscoveryCancelled, DiscoveryTimeout, retire_process
from tofu_repo_kernel._stream import StreamExecutable
from ._native_limits import StreamLimits as StreamLimits

logger, FORMAT, _StreamImage = get_logger(__name__), 'tofu.repository-stream/v2', StreamExecutable


def _finish_cleanup(errors, primary, prefix):
    if not errors:
        return
    if primary is None:
        raise errors[0]
    if hasattr(primary, 'add_note'):
        primary.add_note(prefix + ', '.join(type(e).__name__ for e in errors))


def checkpoint(deadline, cancellation):
    expired = time.monotonic() >= deadline
    if cancellation is not None and cancellation.is_set():
        raise DiscoveryCancelled('native repository stream cancelled', timed_out=expired)
    if expired:
        raise DiscoveryTimeout('native repository stream deadline elapsed')


def _retire(process, primary):
    errors = []
    try:
        retire_process(process)
    except BaseException as error:
        errors.append(error)
    finally:
        while not process.stdin.closed:
            try:
                process.stdin.close()
            except BaseException as error:
                errors.append(error)
                if not isinstance(error, KeyboardInterrupt):
                    break
    if isinstance(primary, (DiscoveryCancelled, DiscoveryTimeout)):
        primary.returncode = process.returncode
    _finish_cleanup(errors, primary, 'native stream cleanup: ')


def _close_and_retire(channel, process, retire_fn, note_prefix):
    primary, channel_error = sys.exc_info()[1], None
    try:
        if channel is not None:
            channel.close()
    except BaseException as error:
        logger.debug('%s%s', note_prefix, type(error).__name__)
        channel_error = error
    finally:
        retire_fn(process, primary or channel_error)
    _finish_cleanup([channel_error] if channel_error is not None else (), primary, note_prefix)
    return primary


class _NativeEOF(ValueError): ...


class StreamFailure(DiscoveryError):
    def __init__(self, status, stage):
        super().__init__(status)
        self.stage, self.args = stage, (f'native repository stream failed during {stage} (status {status})',)


class _Channel:
    def __init__(self, process, deadline, cancellation):
        self.process, self.deadline, self.cancellation, self._output_buffer, self._output_offset, self.selector = process, deadline, cancellation, b'', 0, selectors.DefaultSelector()
        try:
            for stream in (process.stdin, process.stdout, process.stderr):
                os.set_blocking(stream.fileno(), False)
            self.selector.register(process.stderr, selectors.EVENT_READ)
        except BaseException:
            self.selector.close()
            raise

    def close(self):
        self.selector.close()

    def _timeout(self):
        rem = self.deadline - time.monotonic()
        return min(rem, .05) if self.cancellation is not None else rem

    def _drain(self, timeout, target=None):
        for key, _ in self.selector.select(timeout):
            if key.fileobj is target:
                return True
            try:
                if not os.read(key.fd, 65536):
                    self.selector.unregister(key.fileobj)
            except BlockingIOError:
                pass
        return False

    def wait_ready(self, stream, event):
        self.selector.register(stream, event)
        try:
            while True:
                checkpoint(self.deadline, self.cancellation)
                if self._drain(self._timeout(), stream):
                    return
        finally:
            self.selector.unregister(stream)

    def read_output(self):
        while True:
            checkpoint(self.deadline, self.cancellation)
            try:
                return os.read(self.process.stdout.fileno(), 65536)
            except BlockingIOError:
                self.wait_ready(self.process.stdout, selectors.EVENT_READ)

    def read_exact(self, size):
        checkpoint(self.deadline, self.cancellation)
        buf, off = self._output_buffer, self._output_offset
        if size <= len(buf) - off:
            self._output_buffer, self._output_offset = (b'', 0) if off + size == len(buf) else (buf, off + size)
            return buf[off:off + size]
        data, self._output_buffer, self._output_offset = bytearray(buf[off:]), b'', 0
        while (need := size - len(data)) > 0:
            if not (part := self.read_output()):
                raise _NativeEOF('native repository stream ended inside a frame')
            data.extend(part[:need])
            if len(part) > need:
                self._output_buffer, self._output_offset = part, need
        return bytes(data)

    def frame(self, limit, *, allow_fallback=False):
        return None if (length := outline._call('rm_stream_frame_length', {'header_b64': outline.b64encode(self.read_exact(8)).decode('ascii'), 'limit': limit, 'allow_fallback': allow_fallback})) is None else self.read_exact(length)

    def send_request(self, payload, *, close=True):
        view = memoryview(len(payload).to_bytes(8, 'little') + payload)
        while view:
            checkpoint(self.deadline, self.cancellation)
            self.wait_ready(self.process.stdin, selectors.EVENT_WRITE)
            try:
                written = os.write(self.process.stdin.fileno(), view)
            except BlockingIOError:
                continue
            if written <= 0:
                raise ValueError('native repository request made no progress')
            view = view[written:]
        if close:
            self.process.stdin.close()

    def finish(self, *, native_status=True):
        if self._output_offset < len(self._output_buffer) or self.read_output():
            raise ValueError('native repository stream has trailing output')
        while self.process.poll() is None:
            checkpoint(self.deadline, self.cancellation)
            if self.selector.get_map():
                self._drain(min(self.deadline - time.monotonic(), .05))
            else:
                try:
                    self.process.wait(timeout=self._timeout())
                except subprocess.TimeoutExpired:
                    pass
        if native_status and self.process.returncode == 3:
            raise DiscoveryTimeout('native repository discovery deadline elapsed', cancelled=self.cancellation is not None and self.cancellation.is_set())
        checkpoint(self.deadline, self.cancellation)
        if native_status and self.process.returncode:
            raise StreamFailure(self.process.returncode, 'completion')


class NativeStreamScanner:
    def __init__(self, binary, grammar_directory, *, expected_sha256, limits, strict=True, image_factory=None):
        if binary is None and image_factory is None:
            raise ValueError('native stream requires an artifact or an explicit image owner')
        self.binary, self.grammar_directory = (Path(binary).resolve(strict=True) if binary is not None else None), (Path(grammar_directory).resolve(strict=True) if grammar_directory is not None else None)
        self._image_factory, self.expected_sha256, self.limits, self.strict, self.calls, self.discovery_calls, self._counter_lock = image_factory, expected_sha256, limits, strict, 0, 0, Lock()

    def image_scope(self):
        return self._image_factory() if self._image_factory is not None else _StreamImage(self.binary, self.expected_sha256)

    def __call__(self, root, *, path='', focus='', include_refs=True, include_tests=False, timeout=60.0, cancellation=None):
        root, timeout_ns = validate_request(root, timeout)
        root, deadline = os.fsdecode(os.path.abspath(root)), time.monotonic() + timeout
        checkpoint(deadline, cancellation)
        with self.image_scope() as image:
            checkpoint(deadline, cancellation)
            process, channel, stage = image.start(root, self.grammar_directory, timeout_ns, self.limits.arguments()), None, 'discovery'
            try:
                channel = _Channel(process, deadline, cancellation)
                if (raw := channel.frame(self.limits.path_bytes + 1, allow_fallback=True)) is None:
                    from ._native_discovery_fallback import negotiate
                    channel.send_request(negotiate(image, root, deadline, cancellation, self.limits, channel_type=_Channel, retire=_retire, check=checkpoint), close=False)
                    raw = channel.frame(self.limits.path_bytes + 1)
                raw = outline._call('rm_stream_prepare_selection', {'raw_b64': outline.b64encode(raw).decode('ascii'), 'path': outline._to_wire(path), 'focus': outline._to_wire(focus), 'include_refs': include_refs, 'include_tests': include_tests, 'max_source_bytes': outline._MAX_SOURCE_BYTES, 'max_ref_bytes': outline._MAX_REF_BYTES, 'request_bytes': self.limits.request_bytes})
                stage = 'selection'
                channel.send_request(outline.b64decode(raw['payload_b64']))
                stage, extracted, result = 'source', False, outline.RepoMap(root=root, files=[outline._from_wire(f) for f in raw['files']])
                for name_wire, index in raw['selected']:
                    name = outline._from_wire(name_wire)
                    checkpoint(deadline, cancellation)
                    row = outline._call('rm_stream_validate_row', {'raw_b64': outline.b64encode(channel.frame(self.limits.file_frame_bytes)).decode('ascii'), 'expected_index': index, 'name': name_wire, 'strict': self.strict})
                    if row['skip']:
                        continue
                    extracted |= row['extracted']
                    result.add_file(name, outline._extract_python_tags(name, row['text']) if row['is_py'] else [outline.Tag(rel_path=name, **t) for t in row['tags']], row['text'], include_refs)
                stage = 'completion'
                if channel.frame(self.limits.file_frame_bytes):
                    raise ValueError('native repository stream has extra file rows')
                channel.finish()
                with self._counter_lock:
                    self.discovery_calls, self.calls = self.discovery_calls + 1, self.calls + int(extracted)
                return result
            finally:
                primary = _close_and_retire(channel, process, _retire, 'native stream channel close: ')
                if isinstance(primary, _NativeEOF) and process.returncode not in (None, 0):
                    info = outline._call('rm_stream_classify_eof', {'returncode': process.returncode, 'expired': time.monotonic() >= deadline, 'cancelled': cancellation is not None and cancellation.is_set(), 'stage': stage})
                    err = StreamFailure(info['status'], info['stage']) if info['kind'] == 'failure' else (DiscoveryCancelled(info['message'], timed_out=info['timed_out']) if info['kind'] == 'cancelled' else DiscoveryTimeout(info['message']))
                    if info['kind'] != 'failure':
                        err.returncode = process.returncode
                    raise err from primary
