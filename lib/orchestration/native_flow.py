"""Pinned native topology/cursor port over the independent runtime library (Rust-backed)."""
from contextlib import contextmanager
import ctypes as c
import fcntl
import hashlib
import json
import os
from pathlib import Path
import stat
import threading

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowExecutionError, GraphNavigator
from lib.orchestration.native_flow_contract import SPEC

NONE = SPEC['none_index']
_LOOP_ENCODER = json.JSONEncoder(ensure_ascii=False, allow_nan=False, separators=(',', ':'))


class _Step(c.Structure):
    _fields_ = [(n, {'u64': c.c_uint64, 'u32': c.c_uint32}[k]) for n, k in SPEC['step_fields']]


class _Span(c.Structure):
    _fields_ = [(n, {'bytes': c.c_char_p, 'usize': c.c_size_t}[k]) for n, k in SPEC['span_fields']]


def _close_scoped(obj, label: str, body):
    try:
        yield obj
    except BaseException as error:
        try:
            obj.close()
        except BaseException as cleanup:
            error.add_note(f'native Flow {label} cleanup: {cleanup}')
        raise
    else:
        obj.close()


class NativeFlowLibrary:
    """Explicit pinned executable dependency; callers retain its lifecycle."""

    def __init__(self, *, path: Path, sha256: str, maximum_bytes: int):
        if (not isinstance(path, Path) or not path.is_absolute() or not isinstance(sha256, str)
                or len(sha256) != 64 or any(ch not in '0123456789abcdef' for ch in sha256)
                or type(maximum_bytes) is not int or maximum_bytes <= 0):
            raise FlowExecutionError('native Flow requires a pinned library and explicit capacity')
        self._initialize()
        source = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW)
        try:
            info = os.fstat(source)
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= maximum_bytes:
                raise FlowExecutionError('native Flow library exceeds its declared capacity')
            from lib.agent_core.native_process import _memfd, _ADD_SEALS, _ALL_SEALS
            descriptor = _memfd()
            self._fd = descriptor
            digest, length = hashlib.sha256(), 0
            while chunk := os.read(source, 1 << 20):
                length += len(chunk)
                if length > maximum_bytes:
                    raise FlowExecutionError('native Flow library grew beyond capacity')
                digest.update(chunk)
                view = memoryview(chunk)
                while view:
                    count = os.write(descriptor, view)
                    if count <= 0:
                        raise FlowExecutionError('native Flow library snapshot failed')
                    view = view[count:]
            if digest.hexdigest() != sha256:
                raise FlowExecutionError('native Flow library digest differs')
            fcntl.fcntl(descriptor, _ADD_SEALS, _ALL_SEALS)
            self._load_fd(descriptor)
        except BaseException:
            self._release_code()
            raise
        finally:
            os.close(source)
        self.sha256 = sha256

    def _initialize(self):
        self._condition, self._active = threading.Condition(), 0
        self._closed = self._retiring = False
        self._graphs, self._fd, self._library = set(), None, None

    def _load_fd(self, fd: int) -> None:
        self._library = c.CDLL(f'/proc/self/fd/{fd}')
        self._bind()
        if self._library.tofu_flow_abi_version() != SPEC['abi_version']:
            raise FlowExecutionError('native Flow library ABI differs')

    @classmethod
    def from_archive(cls, *, archive: Path, sha256: str, application_version: str, maximum_bytes: int):
        from lib.agent_core.native_artifact import seal_flow_archive
        return cls._from_image(lambda: seal_flow_archive(archive, sha256, application_version, maximum_bytes), sha256)

    @classmethod
    def from_shared_archive(cls, *, image):
        from lib.agent_core.native_image import NativeArchiveImage
        if not isinstance(image, NativeArchiveImage):
            raise FlowExecutionError('native Flow requires an owned archive image')
        return cls._from_image(lambda: image.duplicate_library('optional_flow'), image.sha256)

    @classmethod
    def _from_image(cls, acquire_image, sha256):
        result = cls.__new__(cls)
        result._initialize()
        try:
            with acquire_image() as image:
                result._fd = os.dup(image.fileno())
            result._load_fd(result._fd)
            result.sha256 = sha256
            return result
        except BaseException:
            result._release_code()
            raise

    def _bind(self):
        u, size = c.c_uint64, c.c_size_t
        types = {
            'u64': u, 'u32': c.c_uint32, 'usize': size, 'bytes': c.c_void_p,
            'u64_out': c.POINTER(u), 'u64_array': c.POINTER(u),
            'usize_out': c.POINTER(size), 'step_out': c.POINTER(_Step), 'span_array': c.POINTER(_Span),
        }
        for name, args in SPEC['signatures'].items():
            fn = getattr(self._library, name)
            fn.argtypes, fn.restype = [types[k] for k in args], c.c_uint32
        for name, args in SPEC.get('optional_signatures', {}).items():
            if (fn := getattr(self._library, name, None)) is not None:
                fn.argtypes, fn.restype = [types[k] for k in args], c.c_uint32
        loop_exp = [getattr(self._library, n, None) is not None for n in SPEC['loop_required_symbols']]
        if (any(loop_exp) or getattr(self._library, 'tofu_flow_loop_advance_text', None) is not None) and not all(loop_exp):
            raise FlowExecutionError('native loop capability is incomplete')
        branch_exp = [getattr(self._library, n, None) is not None for n in SPEC['branch_required_symbols']]
        if any(branch_exp) and not all(branch_exp):
            raise FlowExecutionError('native branch capability is incomplete')
        if getattr(self._library, 'tofu_flow_classify_verdict', None) is not None or any(loop_exp) or any(branch_exp):
            import unicodedata
            from lib.orchestration.native_verdict_contract import UNICODE_VERSION
            if unicodedata.unidata_version != UNICODE_VERSION:
                raise FlowExecutionError('native verifier Unicode version differs from host Python')

    @contextmanager
    def _call(self, *, admit_graph=False):
        with self._condition:
            if self._closed or (admit_graph and self._retiring):
                raise FlowExecutionError('native Flow library is closed')
            self._active += 1
        try:
            yield self._library
        finally:
            with self._condition:
                self._active -= 1
                self._condition.notify_all()

    @staticmethod
    def check(status):
        if status == SPEC['statuses']['node_budget']:
            raise FlowExecutionError('walk exceeded node budget — likely an unhandled cycle')
        if status:
            label = next((n for n, v in SPEC['statuses'].items() if v == status), 'unknown')
            raise FlowExecutionError('native Flow refused: ' + label)

    def open_graph(self, *, principal, task_id, nodes, edges):
        owner = principal.require_owner(context='native Flow graph')
        payload = _rust_call('service.encode_native_graph_open', {
            'owner_user_id': owner, 'tenant_id': principal.tenant_id or '',
            'task_id': task_id, 'nodes': nodes, 'edges': edges,
        }).encode()
        with self._call(admit_graph=True) as library:
            buf, handle = c.create_string_buffer(payload), c.c_uint64()
            self.check(library.tofu_flow_graph_open(buf, len(payload), c.byref(handle)))
            try:
                graph = NativeFlowGraph(self, handle.value, nodes, edges)
            except BaseException:
                self.check(library.tofu_flow_graph_close(handle.value))
                raise
            with self._condition:
                self._graphs.add(graph)
            return graph

    def _release_code(self):
        if self._library is not None:
            import _ctypes
            _ctypes.dlclose(self._library._handle)
            self._library = None
        if self._fd is not None:
            os.close(self._fd)
            self._fd = None

    def close(self, *, wait_for_graphs=False):
        with self._condition:
            if self._closed:
                return
            if wait_for_graphs:
                self._retiring = True
                while self._graphs or self._active:
                    self._condition.wait()
                self._closed = True
                self._release_code()
                return
            if self._graphs:
                raise FlowExecutionError('native Flow library still has graph borrowers')
            self._closed = True
            while self._active:
                self._condition.wait()
            if self._graphs:
                self._closed = False
                raise FlowExecutionError('native Flow graph opened during library close')
            self._release_code()


class NativeFlowGraph(GraphNavigator):
    """Presentation adjacency remains detached; execution queries run in Rust."""

    def __init__(self, runtime, handle, nodes, edges):
        adj = GraphNavigator.from_edges(nodes, edges)
        super().__init__(nodes, adj.fwd, adj.rev)
        self.runtime, self.handle, self.closed = runtime, handle, False
        self._names = tuple(nodes)
        self._indices = {name: i for i, name in enumerate(nodes)}

    def index(self, name): return self._indices.get(name, NONE)
    def name(self, index): return None if index == NONE else self._names[index]

    def query(self, operation, a=None, b=None, avoid=None, values=()):
        if self.closed:
            raise FlowExecutionError('native Flow graph is closed')
        indices = (c.c_uint64 * len(values))(*(self.index(n) for n in values))
        cap = max(2, len(self._names) + 2) if operation in ('reachable', 'parallel_plan') else 2
        out, written = (c.c_uint64 * cap)(), c.c_size_t()
        with self.runtime._call() as lib:
            self.runtime.check(lib.tofu_flow_query(
                self.handle, SPEC['queries'][operation], self.index(a), self.index(b),
                self.index(avoid), indices, len(indices), out, len(out), c.byref(written),
            ))
        return tuple(out[:written.value])

    def single_next(self, node_id): return None if node_id not in self._indices else self.name(self.query('single_next', node_id)[0])
    def find_start(self): return self.name(self.query('find_start')[0])
    def loop_parts(self, loop_id): return tuple(self.name(i) for i in self.query('loop_parts', loop_id))
    def find_loop_planner(self, loop_id, body_entry): return self.name(self.query('loop_planner', loop_id, body_entry)[0])
    def find_common_barrier(self, branches): return self.name(self.query('common_barrier', values=branches)[0])
    def reachable(self, start): return {start} if start not in self._indices else {self.name(i) for i in self.query('reachable', start)}

    def can_reach(self, start, target, *, avoid=''):
        if start == target:
            return True
        return False if (start not in self._indices or target not in self._indices) else bool(self.query('can_reach', start, target, avoid=avoid)[0])

    def distance(self, start, target):
        if start == target:
            return 0
        return (1 << 30) if (start not in self._indices or target not in self._indices) else self.query('distance', start, target)[0]

    def supports_native_branch(self):
        return all(getattr(self.runtime._library, n, None) is not None for n in SPEC['branch_required_symbols'])

    def branch_plan(self, node_id, enabled):
        out, written = (c.c_uint64 * max(4, len(self._names) + 1))(), c.c_size_t()
        with self.runtime._call() as lib:
            fn = lib.tofu_flow_branch_plan
            st = fn(self.handle, self.index(node_id), int(enabled), out, len(out), c.byref(written))
            if st == SPEC['statuses']['buffer_small']:
                out = (c.c_uint64 * written.value)()
                st = fn(self.handle, self.index(node_id), int(enabled), out, len(out), c.byref(written))
            self.runtime.check(st)
        return [self.name(i) for i in out[1:written.value]], bool(out[0])

    def branch_choose(self, node_id, verdict, labels):
        parts = [str(verdict or '').encode(), *(str(v or '').encode() for v in labels.values())]
        spans = (_Span * len(parts))(*((v, len(v)) for v in parts))
        out, written = (c.c_uint64 * 2)(), c.c_size_t()
        with self.runtime._call() as lib:
            self.runtime.check(lib.tofu_flow_branch_choose(self.handle, self.index(node_id), spans, len(spans), out, len(out), c.byref(written)))
        return self.name(out[0]), bool(out[1])

    def supports_native_parallel(self):
        return any(getattr(self.runtime._library, n, None) is not None for n in ('tofu_flow_parallel_merge_spans', 'tofu_flow_parallel_merge'))

    def parallel_plan(self, node_id):
        vals = self.query('parallel_plan', node_id)
        return [self.name(i) for i in vals[2:]], self.name(vals[0]), self.name(vals[1])

    def parallel_merge(self, node_id, context, outputs):
        if getattr(self.runtime._library, 'tofu_flow_parallel_merge_spans', None) is not None:
            parts = [context.encode(), *(v.encode() for v in outputs)]
            spans = (_Span * len(parts))(*((v, len(v)) for v in parts))
            out, written = c.create_string_buffer(max(1, sum(len(v) for v in parts) + 2 * len(outputs))), c.c_size_t()
            with self.runtime._call() as lib:
                self.runtime.check(lib.tofu_flow_parallel_merge_spans(self.handle, self.index(node_id), spans, len(spans), out, len(out), c.byref(written)))
            return out[:written.value].decode()
        raw = _LOOP_ENCODER.encode(dict(context=context, outputs=outputs)).encode()
        out, written = c.create_string_buffer(max(1, len(context.encode()) + sum(len(v.encode()) + 2 for v in outputs))), c.c_size_t()
        with self.runtime._call() as lib:
            fn = getattr(lib, 'tofu_flow_parallel_merge', None)
            if fn is None:
                raise FlowExecutionError('native parallel capability absent')
            self.runtime.check(fn(self.handle, self.index(node_id), raw, len(raw), out, len(out), c.byref(written)))
        return out[:written.value].decode()

    def supports_native_verdict(self): return getattr(self.runtime._library, 'tofu_flow_classify_verdict', None) is not None

    def classify_verdict(self, text, *, verifier_role='', loose_fallback=False, strip_feedback=False):
        import sys
        from lib.agent_verdict import emit_native_verdict_result, replan_enabled
        raw, flags = (text or '').encode('utf-8'), SPEC['verdict_flags']
        options = ((flags['virtual_user'] if verifier_role == 'virtual_user' else 0)
                   | (flags['loose_fallback'] if loose_fallback else 0)
                   | (flags['strip_feedback'] if strip_feedback else 0)
                   | (flags['replan_enabled'] if replan_enabled() else 0))
        limit = getattr(sys, 'get_int_max_str_digits', lambda: 0)()
        buf, out, written = c.create_string_buffer(raw), c.create_string_buffer(4096), c.c_size_t()
        with self.runtime._call() as lib:
            fn = getattr(lib, 'tofu_flow_classify_verdict', None)
            if fn is None:
                raise FlowExecutionError('native verdict capability absent')
            st = fn(self.handle, buf, len(raw), options, limit, out, len(out), c.byref(written))
            if st == SPEC['statuses']['buffer_small']:
                out = c.create_string_buffer(written.value)
                st = fn(self.handle, buf, len(raw), options, limit, out, len(out), c.byref(written))
            self.runtime.check(st)
        return emit_native_verdict_result(json.loads(out.raw[:written.value]))

    def supports_native_loop(self):
        return all(getattr(self.runtime._library, n, None) is not None for n in ('tofu_flow_loop_open', 'tofu_flow_loop_advance', 'tofu_flow_loop_close'))

    def _loop_frame(self, name, prefix, payload, transport=None):
        raw = _LOOP_ENCODER.encode(payload).encode()
        out, written = (transport.output if transport is not None else c.create_string_buffer(4096)), c.c_size_t()
        with self.runtime._call() as lib:
            fn = getattr(lib, name)
            st = fn(self.handle, *prefix, raw, len(raw), out, len(out), c.byref(written))
            if st == SPEC['statuses']['buffer_small']:
                out = c.create_string_buffer(written.value)
                if transport is not None:
                    transport.output = out
                st = fn(self.handle, *prefix, raw, len(raw), out, len(out), c.byref(written))
            self.runtime.check(st)
        return json.loads(out[:written.value])

    @contextmanager
    def native_loop(self, node_id, configuration):
        loop = NativeFlowLoop(self, self._loop_frame('tofu_flow_loop_open', (self.index(node_id),), configuration))
        yield from _close_scoped(loop, 'loop', None)

    @contextmanager
    def cursor(self, start, *, stop, budget):
        handle = c.c_uint64()
        with self.runtime._call() as lib:
            self.runtime.check(lib.tofu_flow_cursor_open(self.handle, self.index(start), self.index(stop), budget, c.byref(handle)))
        yield from _close_scoped(NativeFlowCursor(self, handle.value), 'cursor', None)

    def close(self):
        if self.closed:
            return
        with self.runtime._call() as lib:
            self.runtime.check(lib.tofu_flow_graph_close(self.handle))
            self.closed = True
            with self.runtime._condition:
                self.runtime._graphs.discard(self)


class NativeFlowLoop:
    def __init__(self, graph, metadata):
        self.graph, self.handle, self.window, self.closed = graph, metadata['handle'], metadata['window'], False
        self.body = graph.name(metadata['body']) if metadata['body'] is not None else None
        self.exit = graph.name(metadata['exit']) if metadata['exit'] is not None else None
        self.planner = graph.name(metadata['planner']) if metadata['planner'] is not None else None
        self.native_justification = getattr(graph.runtime._library, 'tofu_flow_loop_advance_text', None) is not None
        self._advance_symbol = 'tofu_flow_loop_advance_text' if self.native_justification else 'tofu_flow_loop_advance'
        self._operation_lock, self._closing, self.output = threading.Lock(), False, c.create_string_buffer(4096)

    def advance(self, payload):
        if self.closed or self._closing:
            raise FlowExecutionError('native Flow refused: unknown_handle')
        with self._operation_lock:
            if self.closed or self._closing:
                raise FlowExecutionError('native Flow refused: unknown_handle')
            return self.graph._loop_frame(self._advance_symbol, (self.handle,), payload, self)

    def close(self):
        self._closing = True
        try:
            with self._operation_lock:
                if self.closed:
                    return
                with self.graph.runtime._call() as lib:
                    self.graph.runtime.check(lib.tofu_flow_loop_close(self.graph.handle, self.handle))
                    self.closed, self.output = True, None
        except BaseException:
            self._closing = False
            raise


class NativeFlowCursor:
    def __init__(self, graph, handle):
        self.graph, self.handle, self.closed = graph, handle, False

    def step(self):
        val = _Step()
        with self.graph.runtime._call() as lib:
            self.graph.runtime.check(lib.tofu_flow_cursor_next(self.graph.handle, self.handle, c.byref(val)))
        return val

    def advance(self, target):
        with self.graph.runtime._call() as lib:
            self.graph.runtime.check(lib.tofu_flow_cursor_advance(self.graph.handle, self.handle, self.graph.index(target)))

    def transition(self, target):
        val = _Step()
        with self.graph.runtime._call() as lib:
            if (combined := getattr(lib, 'tofu_flow_cursor_transition', None)) is not None:
                self.graph.runtime.check(combined(self.graph.handle, self.handle, self.graph.index(target), c.byref(val)))
            else:
                self.graph.runtime.check(lib.tofu_flow_cursor_advance(self.graph.handle, self.handle, self.graph.index(target)))
                self.graph.runtime.check(lib.tofu_flow_cursor_next(self.graph.handle, self.handle, c.byref(val)))
        return val

    def close(self):
        if not self.closed:
            with self.graph.runtime._call() as lib:
                self.graph.runtime.check(lib.tofu_flow_cursor_close(self.graph.handle, self.handle))
            self.closed = True


class NativeFlowBinding(GraphNavigator):
    """Defer native allocation until the existing executor's joined run scope."""

    def __init__(self, library, principal, task_id, nodes, edges):
        adj = GraphNavigator.from_edges(nodes, edges)
        super().__init__(nodes, adj.fwd, adj.rev)
        self.library, self.principal, self.task_id, self.edges, self.graph = library, principal, task_id, edges, None

    @contextmanager
    def run_scope(self):
        if self.graph is not None:
            raise FlowExecutionError('native Flow executor is already running')
        self.graph = self.library.open_graph(principal=self.principal, task_id=self.task_id, nodes=self.nodes, edges=self.edges)
        try:
            yield from _close_scoped(self.graph, 'graph', None)
        finally:
            self.graph = None

    def _active(self):
        if self.graph is None:
            raise FlowExecutionError('native Flow query is outside its run scope')
        return self.graph


for _m in (
    'supports_native_branch', 'branch_plan', 'branch_choose', 'supports_native_parallel',
    'parallel_plan', 'parallel_merge', 'supports_native_loop', 'native_loop',
    'single_next', 'find_start', 'loop_parts', 'find_loop_planner',
    'find_common_barrier', 'reachable', 'can_reach', 'distance',
):
    setattr(NativeFlowBinding, _m, lambda self, *a, _m=_m, **kw: getattr(self._active(), _m)(*a, **kw))
