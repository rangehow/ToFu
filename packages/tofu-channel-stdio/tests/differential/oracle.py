"""Python oracle for the Rust stdio binding's differential tests (packages/tofu-channel-stdio).

Responsibility: drive ``sequence.json`` against the reference adapter
(``python -m tests.channels.conformance.reference``) through a core-side link
and print one ``json.dumps(record, ensure_ascii=False)`` line per record, so
the Rust test compares bytes. Modes: ``python`` uses the test-only
``_OracleStdioLink`` over ``lib.channels.protocol.stdio._Peer`` (the retired
production Python ``StdioLink`` was deleted in favor of Rust); ``rust-link``
uses ``lib.channels.protocol.rust_stdio.RustStdioLink``
(``TOFU_CHANNEL_STDIO_LINK_BIN``); ``json`` prints
``json.dumps(json.loads(line), ensure_ascii=False)`` (or ``ERROR``) for each
stdin line. Run with the repository root as cwd and on ``PYTHONPATH``.
Dependencies: ``lib.channels.protocol.stdio._Peer``, ``RustStdioLink``,
the reference adapter.
"""
from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import threading
import time
from typing import Any

from lib.channels.protocol.contract import ERRORS, METHODS, ProtocolError
from lib.channels.protocol.stdio import _Peer


class _OracleStdioLink:
    """Test-only Python core-side stdio oracle kept exclusively for differential tests."""

    def __init__(self, argv: list[str]):
        self._proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        self._host = None
        self.stderr_tail = ''
        assert self._proc.stdout is not None and self._proc.stdin is not None
        self._peer = _Peer(self._proc.stdout, self._proc.stdin, self._handle, name='channel-oracle')
        self._stderr = threading.Thread(target=self._drain, name='channel-oracle-stderr', daemon=True)
        self._peer.start()
        self._stderr.start()

    def bind(self, host) -> None:
        self._host = host

    def _handle(self, method: str, params: dict[str, Any]) -> Any:
        spec = METHODS.get(method)
        if spec is None or spec['direction'] != 'adapter_to_core':
            raise ProtocolError(ERRORS['methodNotFound'], f'The core has no method {method!r}')
        if self._host is None:
            raise ProtocolError(ERRORS['notInitialized'], 'No core endpoint is bound')
        result = getattr(self._host, method)(params)
        return result if spec['kind'] == 'request' else None

    def _drain(self) -> None:
        assert self._proc.stderr is not None
        for raw in self._proc.stderr:
            self.stderr_tail = raw.decode('utf-8', 'replace').strip() or self.stderr_tail

    def request(self, method: str, params: dict[str, Any]) -> Any:
        return self._peer.request(method, params)

    @property
    def returncode(self) -> int | None:
        return self._proc.poll()

    def close(self, timeout: float) -> bool:
        if self._proc.stdin is not None:
            try:
                self._proc.stdin.close()
            except OSError:
                pass
        try:
            self._proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            for sig in (signal.SIGTERM, signal.SIGKILL):
                try:
                    os.killpg(self._proc.pid, sig)
                except ProcessLookupError:
                    break
                try:
                    self._proc.wait(timeout=timeout if sig == signal.SIGTERM else None)
                    break
                except subprocess.TimeoutExpired:
                    continue
        self._peer.join(timeout)
        self._stderr.join(timeout)
        return self._proc.poll() is not None


class Host:
    """Records the adapter's calls in a time-independent summary."""

    def __init__(self):
        self.calls = []

    def events(self, batch):
        self.calls.append(['events', [[event['eventId'], event['parts'][0]['text']] for event in batch['events']]])
        return {}

    def health(self, health):
        self.calls.append(['health', health['state'], health['code']])


def drive(link, host, sequence, emit) -> None:
    for index, step in enumerate(sequence):
        if step.get('wait_idle'):
            deadline = time.monotonic() + 30
            while not (link.request('test/idle', {})['idle'] and any(c[0] == 'events' for c in host.calls)):
                if time.monotonic() > deadline:
                    raise SystemExit('the reference adapter never went idle')
                time.sleep(0.01)
            continue
        try:
            result = link.request(step['method'], step['params'])
        except ProtocolError as error:
            emit({'step': index, 'error': {'code': error.code, 'message': str(error), 'data': error.data}})
            continue
        if step.get('volatile'):
            emit({'step': index, 'keys': sorted(result)})
        else:
            emit({'step': index, 'result': result})
    emit({'host': host.calls})
    closed = link.close(5.0)
    emit({'closed': closed, 'returncode': link.returncode})


def main() -> int:
    mode = sys.argv[1]
    emit = lambda record: print(json.dumps(record, ensure_ascii=False), flush=True)  # noqa: E731
    if mode == 'json':
        for line in sys.stdin.buffer:
            try:
                print(json.dumps(json.loads(line.decode('utf-8')), ensure_ascii=False), flush=True)
            except (UnicodeDecodeError, ValueError):
                print('ERROR', flush=True)
        return 0
    with open(sys.argv[2], encoding='utf-8') as handle:
        sequence = json.load(handle)
    argv = [sys.executable, '-m', 'tests.channels.conformance.reference']
    if mode == 'python':
        Link = _OracleStdioLink
    else:
        from lib.channels.protocol.rust_stdio import RustStdioLink as Link
    link = Link(argv)
    host = Host()
    link.bind(host)
    drive(link, host, sequence, emit)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
