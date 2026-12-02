"""Private loopback relay from the resident execution host to a bridge owner."""
from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
import json
import os
import socket
import struct
import threading
import time
from pathlib import Path

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call
from lib.tasks_pkg.generated_command_control import ACKNOWLEDGEMENT_SECONDS

logger = get_logger(__name__)
_LENGTH = struct.Struct('!I')
_IO_ERRORS = (OSError, ValueError, TypeError, struct.error)


class RelayUnavailable(RuntimeError):
    """The bridge owner (API process) gave no acknowledged answer."""


def _encode(value) -> bytes:
    data = json.dumps(value, separators=(',', ':'), allow_nan=False).encode('utf-8')
    return _LENGTH.pack(len(data)) + data


def _shutdown_sock(sock, *, close: bool = True) -> None:
    for fn in ((lambda: sock.shutdown(socket.SHUT_RDWR)), *((sock.close,) if close else ())):
        try:
            fn()
        except OSError:
            pass


def _read_exact(connection, count, deadline=None, cancel_event=None, cancel_obs=None) -> bytes:
    chunks = bytearray()
    while len(chunks) < count:
        if cancel_event is not None and cancel_event.is_set():
            raise _Cancelled()
        wait = None if deadline is None else deadline - time.monotonic()
        if wait is not None and wait <= 0:
            raise TimeoutError('Bridge owner did not answer in time')
        connection.settimeout(
            wait if cancel_event is None else (cancel_obs if wait is None else min(wait, cancel_obs)))
        try:
            chunk = connection.recv(count - len(chunks))
        except TimeoutError:
            continue
        if not chunk:
            raise OSError('Bridge relay connection closed')
        chunks.extend(chunk)
    return bytes(chunks)


def _read_frame(connection, deadline=None, cancel_event=None, cancel_obs=None):
    length = _LENGTH.unpack(_read_exact(connection, _LENGTH.size, deadline, cancel_event, cancel_obs))[0]
    return json.loads(_read_exact(connection, length, deadline, cancel_event, cancel_obs))


class _Cancelled(Exception):
    pass


_CANCELLED = object()


def is_cancelled(value) -> bool:
    return value is _CANCELLED


class RelayServer:
    """Loopback listener owned by the API process; one thread per call."""

    def __init__(self, path: Path, *, format: str, methods: dict, name: str,
                 session_methods: frozenset = frozenset()) -> None:
        self._path, self._format, self._name, self._token = Path(path), format, name, ''
        self._methods, self._session_methods = methods, frozenset(session_methods) & frozenset(methods)
        self._listener = self._accept_thread = None
        self._lock, self._closing = threading.Lock(), threading.Event()
        self._calls: dict[threading.Thread, threading.Event] = {}
        self._idle: dict[threading.Thread, socket.socket] = {}

    def start(self) -> dict:
        if self._listener is not None:
            raise RuntimeError(f'{self._name} relay already has a lifecycle')
        self._listener = socket.create_server(('127.0.0.1', 0))
        port = self._listener.getsockname()[1]
        self._accept_thread = threading.Thread(
            target=self._accept_loop, name=f'{self._name}-relay-accept', daemon=True)
        self._accept_thread.start()
        pub = _rust_call('runtime.loopback_relay.publish_record', {
            'path': str(self._path), 'format': self._format, 'port': port,
            'pid': os.getpid(), 'token': self._token or None,
        })
        self._token = pub['token']
        logger.info('[BridgeRelay] %s owner listening on 127.0.0.1:%d', self._name, port)
        return {'host': pub['host'], 'port': pub['port']}

    def _accept_loop(self) -> None:
        while not self._closing.is_set():
            try:
                connection, _ = self._listener.accept()
            except OSError:
                return
            connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            cancel = threading.Event()
            thread = threading.Thread(target=self._serve, args=(connection, cancel),
                                      name=f'{self._name}-relay-call', daemon=True)
            with self._lock:
                if self._closing.is_set():
                    connection.close()
                    return
                self._calls[thread] = cancel
            thread.start()

    def _next_request(self, connection, deadline):
        if deadline is not None:
            return _read_frame(connection, deadline)
        current = threading.current_thread()
        with self._lock:
            if self._closing.is_set():
                return None
            self._idle[current] = connection
        try:
            connection.settimeout(None)
            first = connection.recv(_LENGTH.size)
        except OSError:
            return None
        finally:
            with self._lock:
                self._idle.pop(current, None)
        if not first:
            return None
        header = first + (_read_exact(connection, _LENGTH.size - len(first)) if len(first) < _LENGTH.size else b'')
        return json.loads(_read_exact(connection, _LENGTH.unpack(header)[0]))

    def _validate(self, request) -> dict:
        d = request if isinstance(request, dict) else {}
        return _rust_call('runtime.loopback_relay.validate_request', {
            'is_dict': isinstance(request, dict), 'format': d.get('format'), 'token': d.get('token'),
            'method': d.get('method'), 'params_is_dict': isinstance(d.get('params'), dict),
            'keep': d.get('keep'), 'expected_format': self._format, 'expected_token': self._token,
            'methods': list(self._methods), 'session_methods': list(self._session_methods),
        })

    def _serve(self, connection, cancel) -> None:
        watcher, fmt = None, self._format
        try:
            deadline = time.monotonic() + ACKNOWLEDGEMENT_SECONDS
            while (request := self._next_request(connection, deadline)) is not None:
                verdict = self._validate(request)
                keep = bool(verdict.get('keep')) if verdict['accepted'] else False
                if not verdict['accepted']:
                    response = verdict['response']
                else:
                    if not keep:
                        watcher = threading.Thread(target=self._watch_peer, args=(connection, cancel),
                                                   name=f'{self._name}-relay-peer', daemon=True)
                        watcher.start()
                    try:
                        response = {'format': fmt, 'result': self._methods[verdict['method']](request['params'], cancel), 'error': None}
                    except (KeyError, TypeError, ValueError) as exc:
                        response = {'format': fmt, 'result': None, 'error': f'relay_bad_request: {type(exc).__name__}'}
                    if keep:
                        response['kept'] = True
                connection.settimeout(ACKNOWLEDGEMENT_SECONDS)
                connection.sendall(_encode(response))
                if not keep:
                    break
                deadline = None
        except _IO_ERRORS as exc:
            logger.info('[BridgeRelay] %s call ended without a response: %s', self._name, type(exc).__name__)
        except Exception:
            logger.exception('[BridgeRelay] %s call failed', self._name)
        finally:
            _shutdown_sock(connection)
            if watcher is not None:
                watcher.join()
            with self._lock:
                self._calls.pop(threading.current_thread(), None)

    @staticmethod
    def _watch_peer(connection, cancel) -> None:
        try:
            connection.settimeout(None)
            connection.recv(1)
        except OSError:
            pass
        cancel.set()

    def close(self, timeout: float | None = None) -> bool:
        self._closing.set()
        if self._listener is not None:
            _shutdown_sock(self._listener)
        with self._lock:
            calls, idle = dict(self._calls), list(self._idle.values())
        for cancel in calls.values():
            cancel.set()
        for connection in idle:
            _shutdown_sock(connection, close=False)
        deadline = None if timeout is None else time.monotonic() + timeout
        for thread in (*calls, *((self._accept_thread,) if self._accept_thread is not None else ())):
            thread.join(None if deadline is None else max(0.0, deadline - time.monotonic()))
        if self._token:
            _rust_call('runtime.loopback_relay.cleanup_record', {'path': str(self._path), 'token': self._token})
        return not any(thread.is_alive() for thread in calls)


class _Session:
    def __init__(self) -> None:
        self._lock, self._closed = threading.Lock(), False
        self._connections: dict[Path, tuple[threading.Lock, list]] = {}

    def slot(self, path: Path):
        with self._lock:
            return None if self._closed else self._connections.setdefault(path, (threading.Lock(), [None]))

    def close(self) -> None:
        with self._lock:
            self._closed = True
            slots = list(self._connections.values())
            self._connections.clear()
        for lock, holder in slots:
            with lock:
                if holder[0] is not None:
                    holder[0][1].close()
                    holder[0] = None


_SESSION: ContextVar[_Session | None] = ContextVar('loopback_relay_session', default=None)


@contextmanager
def relay_session():
    session = _Session()
    token = _SESSION.set(session)
    try:
        yield
    finally:
        _SESSION.reset(token)
        session.close()


class RelayClient:
    """Forwards bridge verbs to the published bridge owner."""

    def __init__(self, path: Path, *, format: str, name: str,
                 cancel_observation_seconds: float, owner_label: str = 'API process',
                 session_methods: frozenset = frozenset()) -> None:
        self._path, self._format, self._name, self._owner_label = Path(path), format, name, owner_label
        self._cancel_observation_seconds = cancel_observation_seconds
        self._session_methods = frozenset(session_methods)

    def _endpoint(self) -> dict:
        res = _rust_call('runtime.loopback_relay.read_and_validate_endpoint', {
            'path': str(self._path), 'format': self._format, 'name': self._name, 'owner_label': self._owner_label,
        })
        if not res['ok']:
            raise RelayUnavailable(res['error'])
        return res['record']

    def _unreachable(self, exc: Exception) -> RelayUnavailable:
        return RelayUnavailable(f'The {self._name} owner ({self._owner_label}) is unreachable: {type(exc).__name__}')

    def _exchange(self, conn, token: str, method: str, params: dict, deadline,
                  *, keep: bool = False, cancel_event=None):
        req = {'format': self._format, 'token': token, 'method': method, 'params': params}
        if keep:
            req['keep'] = True
        conn.settimeout(ACKNOWLEDGEMENT_SECONDS)
        conn.sendall(_encode(req))
        return _read_frame(conn, deadline, cancel_event, self._cancel_observation_seconds)

    def call(self, method: str, params: dict, *, wait_seconds: float | None = 0.0, cancel_event=None):
        session = _SESSION.get() if method in self._session_methods else None
        slot = session.slot(self._path) if session is not None else None
        if slot is not None and slot[0].acquire(blocking=False):
            try:
                return self._session_call(slot[1], method, params)
            finally:
                slot[0].release()
        from tofu_db._loopback import create_connection
        endpoint = self._endpoint()
        deadline = (None if wait_seconds is None else
                    time.monotonic() + max(0.0, float(wait_seconds)) + ACKNOWLEDGEMENT_SECONDS)
        try:
            with create_connection((endpoint['host'], endpoint['port']), ACKNOWLEDGEMENT_SECONDS) as conn:
                response = self._exchange(conn, endpoint['token'], method, params, deadline, cancel_event=cancel_event)
        except _Cancelled:
            return _CANCELLED
        except _IO_ERRORS as exc:
            raise self._unreachable(exc) from exc
        return self._result(response)

    def _result(self, response):
        d = response if isinstance(response, dict) else {}
        verdict = _rust_call('runtime.loopback_relay.validate_response', {
            'is_dict': isinstance(response, dict), 'format': d.get('format'),
            'error': d.get('error'), 'kept': d.get('kept'),
            'expected_format': self._format, 'name': self._name,
        })
        if not verdict['ok']:
            raise RelayUnavailable(verdict['error'])
        return d.get('result')

    def _session_call(self, holder: list, method: str, params: dict):
        from tofu_db._loopback import create_connection
        if holder[0] is not None:
            try:
                resp = self._exchange(holder[0][1], holder[0][0], method, params,
                                      time.monotonic() + ACKNOWLEDGEMENT_SECONDS, keep=True)
                if isinstance(resp, dict) and resp.get('kept') is True:
                    return self._result(resp)
            except _IO_ERRORS:
                pass
            holder[0][1].close()
            holder[0] = None
        endpoint = self._endpoint()
        conn = None
        try:
            conn = create_connection((endpoint['host'], endpoint['port']), ACKNOWLEDGEMENT_SECONDS)
            resp = self._exchange(conn, endpoint['token'], method, params,
                                  time.monotonic() + ACKNOWLEDGEMENT_SECONDS, keep=True)
        except _IO_ERRORS as exc:
            if conn is not None:
                conn.close()
            raise self._unreachable(exc) from exc
        if isinstance(resp, dict) and resp.get('kept') is True:
            holder[0] = (endpoint['token'], conn)
        else:
            conn.close()
        return self._result(resp)


class OwnerSelection:
    """One bridge's owner choice for this process, from its process role."""

    def __init__(self, *, name: str, record_path, make_server, make_client, owner_role: str = 'api',
                 relay_roles: tuple[str, ...] = ('execution', 'execution_shard')) -> None:
        self._name, self._record_path = name, record_path
        self._make_server, self._make_client = make_server, make_client
        self._owner_role, self._relay_roles = owner_role, relay_roles
        self._lock, self._client, self._server = threading.Lock(), None, None

    def selected(self):
        return self._client

    def configure(self, *, process_role: str, environ) -> str:
        project = (environ.get('TOFU_PROJECT_PATH') or '').strip()
        with self._lock:
            choice = _rust_call('runtime.loopback_relay.select_owner_role', {
                'name': self._name, 'process_role': process_role, 'owner_role': self._owner_role,
                'relay_roles': list(self._relay_roles), 'project': project,
            })
            role = choice['role']
            if role == 'owner' and self._server is None:
                self._server = self._make_server(self._record_path(choice['project']))
                self._server.start()
            elif role == 'relay':
                self._client = self._make_client(self._record_path(choice['project']))
            return role

    def stop(self, timeout: float = 2.0) -> bool:
        with self._lock:
            server, self._server, self._client = self._server, None, None
        return True if server is None else server.close(timeout)
