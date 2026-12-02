"""Bounded host-loopback relay for explicit QEMU control-plane services."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import selectors
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from pathlib import Path

_CONNECT_TIMEOUT_SECONDS = 5.0
_IDLE_TIMEOUT_SECONDS = 360.0
_WRITE_TIMEOUT_SECONDS = 120.0
_MAX_CONFIG_BYTES = 16 * 1024
_MAX_CONNECTIONS = 32


@dataclass
class _ByteBudget:
    remaining: int
    lock: threading.Lock

    def consume(self, amount: int) -> None:
        with self.lock:
            if amount > self.remaining:
                raise PermissionError("loopback service byte budget exhausted")
            self.remaining -= amount


def _write_with_timeout(target: socket.socket, payload: bytes) -> None:
    target.setblocking(True)
    target.settimeout(_WRITE_TIMEOUT_SECONDS)
    try:
        target.sendall(payload)
    finally:
        target.settimeout(None)
        target.setblocking(False)


def _relay(left: socket.socket, right: socket.socket, budget: _ByteBudget) -> None:
    selector = selectors.DefaultSelector()
    for endpoint in (left, right):
        endpoint.setblocking(False)
        selector.register(endpoint, selectors.EVENT_READ)
    last_activity = time.monotonic()
    try:
        while selector.get_map():
            ready = selector.select(timeout=1.0)
            if not ready:
                if time.monotonic() - last_activity >= _IDLE_TIMEOUT_SECONDS:
                    return
                continue
            for key, _ in ready:
                source = key.fileobj
                target = right if source is left else left
                try:
                    payload = source.recv(64 * 1024)
                except BlockingIOError:
                    continue
                except ConnectionResetError:
                    payload = b""
                if not payload:
                    selector.unregister(source)
                    with contextlib.suppress(OSError):
                        target.shutdown(socket.SHUT_WR)
                    continue
                budget.consume(len(payload))
                _write_with_timeout(target, payload)
                last_activity = time.monotonic()
    finally:
        selector.close()


def _peer_uid(connection: socket.socket) -> int:
    try:
        _pid, uid, _gid = struct.unpack(
            "3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        )
    except (OSError, struct.error):
        return -1
    return uid


def _serve_connection(connection: socket.socket, *, host_port: int, budget: _ByteBudget) -> None:
    upstream: socket.socket | None = None
    try:
        upstream = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        upstream.settimeout(_CONNECT_TIMEOUT_SECONDS)
        upstream.connect(("127.0.0.1", host_port))
        upstream.settimeout(None)
        _relay(connection, upstream, budget)
    except (OSError, PermissionError):
        return
    finally:
        if upstream is not None:
            upstream.close()
        connection.close()


def _child_main(listen_fd: int) -> int:
    config = json.loads(sys.stdin.buffer.readline(_MAX_CONFIG_BYTES))
    host_port = int(config["host_port"])
    maximum_bytes = int(config["maximum_bytes"])
    maximum_connections = int(config["maximum_connections"])
    if not 1 <= host_port <= 65535:
        raise ValueError("loopback service host port is invalid")
    if maximum_bytes < 1024 * 1024:
        raise ValueError("loopback service byte budget is too small")
    if not 1 <= maximum_connections <= _MAX_CONNECTIONS:
        raise ValueError("loopback service connection limit is invalid")
    listener = socket.socket(fileno=listen_fd)
    listener.settimeout(0.5)
    budget = _ByteBudget(maximum_bytes, threading.Lock())
    slots = threading.BoundedSemaphore(maximum_connections)
    stopping = threading.Event()

    def stop_on_parent_close() -> None:
        sys.stdin.buffer.read()
        stopping.set()

    threading.Thread(target=stop_on_parent_close, daemon=True).start()
    signal.signal(signal.SIGTERM, lambda *_: stopping.set())
    workers: set[threading.Thread] = set()
    try:
        while not stopping.is_set():
            try:
                connection, _address = listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            if _peer_uid(connection) != os.getuid() or not slots.acquire(timeout=5.0):
                connection.close()
                continue

            def worker(client: socket.socket) -> None:
                try:
                    _serve_connection(client, host_port=host_port, budget=budget)
                finally:
                    slots.release()

            thread = threading.Thread(target=worker, args=(connection,), daemon=True)
            workers.add(thread)
            thread.start()
            workers = {item for item in workers if item.is_alive()}
    finally:
        listener.close()
        for worker in workers:
            worker.join(timeout=2.0)
    return 0


class LoopbackServiceRelay:
    """Lifecycle owner for one fixed host-loopback destination."""

    def __init__(
        self,
        *,
        socket_path: Path,
        host_port: int,
        maximum_bytes: int,
        maximum_connections: int,
    ) -> None:
        from serverctl_pkg._rust_bridge import call as _rust_call

        self.host_port = int(host_port)
        self.maximum_bytes = int(maximum_bytes)
        self.maximum_connections = int(maximum_connections)
        plan = _rust_call(
            "rootless_vm_loopback_init_plan",
            {
                "socket_path": str(socket_path),
                "host_port": self.host_port,
                "maximum_bytes": self.maximum_bytes,
                "maximum_connections": self.maximum_connections,
                "uid": os.getuid(),
                "home": str(Path.home()),
            },
        )
        parent = Path(plan["parent"])
        self.socket_path = Path(plan["socket_path"])
        self._parent_fd: int | None = os.open(
            parent, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW
        )
        socket_reference = f"/proc/self/fd/{self._parent_fd}/{self.socket_path.name}"
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            self._listener.bind(socket_reference)
        except Exception:
            self._listener.close()
            os.close(self._parent_fd)
            self._parent_fd = None
            raise
        self.socket_path.chmod(0o600)
        self._listener.listen(self.maximum_connections)
        self.process: subprocess.Popen[bytes] | None = None

    def start(self) -> None:
        from serverctl_pkg._rust_bridge import call as _rust_call

        if self.process is not None:
            raise RuntimeError("loopback service relay is already started")
        plan = _rust_call(
            "rootless_vm_loopback_start_plan",
            {
                "python_executable": sys.executable,
                "script_path": str(Path(__file__).resolve()),
                "listen_fd": self._listener.fileno(),
                "host_port": self.host_port,
                "maximum_bytes": self.maximum_bytes,
                "maximum_connections": self.maximum_connections,
            },
        )
        self.process = subprocess.Popen(
            plan["argv"],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            pass_fds=(self._listener.fileno(),),
            start_new_session=True,
            env={"PATH": os.defpath, "LANG": "C", "LC_ALL": "C"},
        )
        assert self.process.stdin is not None
        self.process.stdin.write(plan["config_line"].encode())
        self.process.stdin.flush()
        self._listener.close()
        time.sleep(0.05)
        if self.process.poll() is not None:
            error = self.process.stderr.read().decode(errors="replace") if self.process.stderr else ""
            raise RuntimeError(f"loopback service relay failed to start: {error.strip()}")

    def is_alive(self) -> bool:
        return self.process is not None and self.process.poll() is None

    def stop(self) -> None:
        if self.process is None:
            self._listener.close()
            self.socket_path.unlink(missing_ok=True)
            self._close_parent_fd()
            return
        process, self.process = self.process, None
        if process.stdin:
            process.stdin.close()
        try:
            process.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            process.terminate()
            try:
                process.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=2.0)
        if process.stderr:
            process.stderr.close()
        self.socket_path.unlink(missing_ok=True)
        self._close_parent_fd()

    def _close_parent_fd(self) -> None:
        if self._parent_fd is not None:
            os.close(self._parent_fd)
            self._parent_fd = None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--listen-fd", type=int, required=True)
    return _child_main(parser.parse_args(argv).listen_fd)


if __name__ == "__main__":
    raise SystemExit(main())


__all__ = ["LoopbackServiceRelay"]
