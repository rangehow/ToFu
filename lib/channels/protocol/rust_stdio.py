"""Core side of the stdio binding through the Rust link (packages/tofu-channel-stdio).

Responsibility: the sole core-side stdio binding (``bind``, ``request``,
``returncode``, ``close(timeout)``, ``stderr_tail``) for ``AdapterHost``, with
the adapter child owned by the Rust ``tofu-channel-stdio-link`` binary.
``link_binary()`` discovers the executable in order: ``TOFU_CHANNEL_STDIO_LINK_BIN``
(fail-closed when set to a non-executable path), a packaged ``tofu-channel-stdio-link``
on ``PATH``, then the repository's compiled release binary
``packages/tofu-channel-stdio/target/release/tofu-channel-stdio-link``. The binary
runs in its own session with the given environment and directory, which the adapter
inherits; this side speaks JSON-RPC lines with it through ``stdio._Peer``. Requests
are forwarded to the adapter with their errors intact; the adapter's ``events`` and
``health`` reach the bound host here. Link controls start with ``$/``: ``$/close``
carries the close timeout before stdin closes, ``$/status`` (adapter exit) and
``$/exit`` (link exit) report the adapter's return code and stderr tail on the
reader thread, while the link's own stderr is drained separately for spawn/crash
diagnostics.

Entry points: ``RustStdioLink``, ``link_binary``, ``LINK_BIN_ENV``.
Dependencies: ``stdio._Peer``, ``contract``.
"""
from __future__ import annotations

import math
import os
import shutil
import subprocess
import threading
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

from lib.channels.protocol.contract import ERRORS, METHODS, ProtocolError
from lib.channels.protocol.stdio import _Peer

LINK_BIN_ENV = 'TOFU_CHANNEL_STDIO_LINK_BIN'
_BINARY_NAME = 'tofu-channel-stdio-link'
_RELEASE_BINARY = (
    Path(__file__).resolve().parents[3]
    / 'packages'
    / 'tofu-channel-stdio'
    / 'target'
    / 'release'
    / _BINARY_NAME
)


def _is_executable_file(path: str | os.PathLike[str]) -> bool:
    return os.path.isfile(path) and os.access(path, os.X_OK)


def link_binary() -> str | None:
    """The selected ``tofu-channel-stdio-link`` executable, or None.

    Resolution order:
    1. ``TOFU_CHANNEL_STDIO_LINK_BIN`` when set and non-empty (fails closed with
       ``RuntimeError`` if it does not name an executable file).
    2. ``tofu-channel-stdio-link`` on ``PATH``.
    3. The repository's compiled release binary
       ``packages/tofu-channel-stdio/target/release/tofu-channel-stdio-link``.
    """
    configured = os.environ.get(LINK_BIN_ENV, '')
    if configured:
        if _is_executable_file(configured):
            return configured
        raise RuntimeError(
            f'{LINK_BIN_ENV} does not name an executable {_BINARY_NAME} binary: {configured!r}'
        )
    packaged = shutil.which(_BINARY_NAME)
    if packaged and _is_executable_file(packaged):
        return packaged
    if _is_executable_file(_RELEASE_BINARY):
        return str(_RELEASE_BINARY)
    return None


class RustStdioLink:
    """Core side of the stdio binding: one adapter child behind the Rust link binary."""

    def __init__(
        self,
        argv: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        cwd: str | os.PathLike[str] | None = None,
        binary: str | os.PathLike[str] | None = None,
    ):
        argv_list = list(argv)
        if not argv_list:
            raise ValueError('argv must not be empty')
        if binary is not None:
            resolved = os.fspath(binary)
            if not _is_executable_file(resolved):
                raise RuntimeError(f'{_BINARY_NAME} binary is not executable: {resolved!r}')
        else:
            resolved = link_binary()
            if not resolved:
                raise RuntimeError(
                    f'{_BINARY_NAME} binary not found; build packages/tofu-channel-stdio '
                    f'(cargo build --release --bin {_BINARY_NAME}), install {_BINARY_NAME} on PATH, '
                    f'or set {LINK_BIN_ENV} (checked PATH and {_RELEASE_BINARY})'
                )
        self._proc = subprocess.Popen(
            [os.path.abspath(resolved), '--', *argv_list],
            cwd=cwd,
            env=dict(env) if env is not None else None,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        self._host = None
        self._state_lock = threading.Lock()
        self._close_lock = threading.Lock()
        self._close_sent = False
        self._status: dict[str, Any] = {'returncode': None, 'stderrTail': ''}
        self._link_stderr_tail = ''
        self._exited = False
        self._peer = _Peer(
            self._proc.stdout,
            self._proc.stdin,
            self._handle,
            name='channel-adapter-rust-link',
            reader_hook=self._on_control,
        )
        self._stderr = threading.Thread(
            target=self._drain_link_stderr,
            name='channel-adapter-rust-link-stderr',
            daemon=True,
        )
        self._peer.start()
        self._stderr.start()

    def bind(self, host) -> None:
        self._host = host

    def _drain_link_stderr(self) -> None:
        assert self._proc.stderr is not None
        for raw in self._proc.stderr:
            line = raw.decode('utf-8', 'replace').strip()
            if line:
                with self._state_lock:
                    self._link_stderr_tail = line

    def _on_control(self, message: dict[str, Any]) -> bool:
        method = message.get('method')
        if method not in ('$/status', '$/exit'):
            return False
        params = message.get('params')
        with self._state_lock:
            if isinstance(params, dict):
                rc = params.get('returncode')
                if rc is None:
                    rc = self._status['returncode']
                tail = str(params.get('stderrTail') or '') or self._status['stderrTail']
                self._status = {'returncode': rc, 'stderrTail': tail}
            if method == '$/exit':
                self._exited = True
        return True

    def _handle(self, method: str, params: dict[str, Any]) -> Any:
        spec = METHODS.get(method)
        if spec is None or spec['direction'] != 'adapter_to_core':
            raise ProtocolError(ERRORS['methodNotFound'], f'The core has no method {method!r}')
        if self._host is None:
            raise ProtocolError(ERRORS['notInitialized'], 'No core endpoint is bound')
        result = getattr(self._host, method)(params)
        return result if spec['kind'] == 'request' else None

    def request(self, method: str, params: dict[str, Any]) -> Any:
        return self._peer.request(method, params)

    @property
    def returncode(self) -> int | None:
        with self._state_lock:
            rc = self._status['returncode']
            exited = self._exited
        if rc is not None:
            return rc
        link_rc = self._proc.poll()
        if link_rc is not None and not exited and (link_rc != 0 or self._peer.closed):
            return link_rc
        return None

    @property
    def stderr_tail(self) -> str:
        with self._state_lock:
            return self._status['stderrTail'] or self._link_stderr_tail

    def close(self, timeout: float) -> bool:
        """Hand the timeout to the link and close its stdin; it closes and reaps the adapter, then exits."""
        timeout_value = float(timeout)
        if not math.isfinite(timeout_value):
            raise ValueError('timeout must be finite')
        timeout_value = max(0.0, timeout_value)
        with self._close_lock:
            if not self._close_sent:
                self._close_sent = True
                try:
                    self._peer.notify('$/close', {'timeout': timeout_value})
                except ProtocolError:
                    pass  # the link is gone; its exit is reaped below
                if self._proc.stdin is not None:
                    try:
                        self._proc.stdin.close()
                    except OSError:
                        pass
        self._proc.wait()  # the link escalates to SIGKILL of the adapter group, so it always ends
        self._peer.join_reader()
        self._stderr.join()
        if not self._peer.reader_alive() and self._proc.stdout is not None:
            try:
                self._proc.stdout.close()
            except OSError:
                pass
        if not self._stderr.is_alive() and self._proc.stderr is not None:
            try:
                self._proc.stderr.close()
            except OSError:
                pass
        self._peer.join(timeout_value)
        with self._state_lock:
            return self._exited and self._status['returncode'] is not None


__all__ = ['LINK_BIN_ENV', 'RustStdioLink', 'link_binary']
