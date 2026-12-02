"""Ephemeral public-Internet proxy for a rootless QEMU guest."""

from __future__ import annotations

import argparse
import base64
import contextlib
import errno
import fcntl
import json
import os
import selectors
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from urllib.request import ProxyHandler, Request, build_opener

_REPO_ROOT = str(Path(__file__).resolve().parent.parent)
if _REPO_ROOT not in sys.path:
    sys.path.insert(0, _REPO_ROOT)

from serverctl_pkg._rust_bridge import (  # noqa: E402
    call as _rust_call,
    resolve_cli_bin as _resolve_cli_bin,
    set_cli_bin as _set_cli_bin,
)

_MAX_HEADER_BYTES = 64 * 1024
_CONNECT_TIMEOUT_SEC = 15.0
_RELAY_WRITE_TIMEOUT_SEC = 120.0
_IDLE_TIMEOUT_SEC = 90.0
_MAX_CONNECTIONS = 48
_GLOBAL_CONNECTIONS = 16


def _is_global_address(value: str) -> bool:
    """Only globally routable unicast destinations may leave the host."""
    return bool(_rust_call("rootless_vm_egress_is_global_address", {"value": value}))


def _is_ip_literal(host: str) -> bool:
    return bool(_rust_call("rootless_vm_egress_is_ip_literal", {"host": host}))


def _validated_hostname(host: str) -> str:
    return str(_rust_call("rootless_vm_egress_validated_hostname", {"host": host}))


def _safe_addresses_direct(host: str, port: int) -> list[tuple[int, tuple]]:
    ascii_host = _validated_hostname(host)
    answers = socket.getaddrinfo(
        ascii_host, port, type=socket.SOCK_STREAM, proto=socket.IPPROTO_TCP
    )
    if not answers:
        raise ValueError("destination did not resolve")
    resolved = [(family, sockaddr) for family, _, _, _, sockaddr in answers]
    if any(not _is_global_address(str(sockaddr[0])) for _, sockaddr in resolved):
        raise PermissionError("destination resolves to a non-public address")
    return list(dict.fromkeys(resolved))


def _sockaddr_entry(ip: str, is_v6: bool, port: int) -> tuple[int, tuple]:
    if is_v6:
        return (socket.AF_INET6, (ip, port, 0, 0))
    return (socket.AF_INET, (ip, port))


def _safe_addresses_doh(host: str, port: int, upstream_proxy: str) -> list[tuple[int, tuple]]:
    plan = _rust_call("rootless_vm_egress_doh_plan", {"host": host})
    if plan["kind"] == "literal":
        return [_sockaddr_entry(plan["ip"], bool(plan["is_v6"]), port)]
    opener = build_opener(ProxyHandler({"https": upstream_proxy}))
    responses: list[dict] = []
    for url in plan["urls"]:
        request = Request(url, headers={"Accept": "application/dns-json"})
        try:
            with opener.open(request, timeout=_CONNECT_TIMEOUT_SEC) as response:
                responses.append(json.load(response))
        except Exception:
            continue
    parsed = _rust_call("rootless_vm_egress_parse_doh", {"responses": responses})
    return [_sockaddr_entry(item["ip"], bool(item["is_v6"]), port) for item in parsed["addresses"]]


def _connect_through_upstream(upstream_proxy: str, address: str, port: int) -> socket.socket:
    plan = _rust_call(
        "rootless_vm_egress_upstream_connect_plan",
        {"upstream_proxy": upstream_proxy, "address": address, "port": port},
    )
    connection: socket.socket | None = None
    try:
        connection = socket.create_connection(
            (plan["proxy_host"], int(plan["proxy_port"])), timeout=_CONNECT_TIMEOUT_SEC
        )
        connection.sendall(base64.b64decode(plan["request_b64"]))
        head, extra = _read_head(connection)
        _rust_call(
            "rootless_vm_egress_upstream_check_response",
            {"head_b64": base64.b64encode(head).decode("ascii"), "extra_len": len(extra)},
        )
        connection.settimeout(None)
        return connection
    except Exception:
        if connection is not None:
            with contextlib.suppress(OSError):
                connection.close()
        raise OSError("configured upstream proxy connection failed") from None


def _connect_public(host: str, port: int, upstream_proxy: str | None) -> socket.socket:
    if not 1 <= port <= 65535:
        raise ValueError("invalid destination port")
    last_error: OSError | None = None
    addresses = (
        _safe_addresses_doh(host, port, upstream_proxy)
        if upstream_proxy
        else _safe_addresses_direct(host, port)
    )
    for family, sockaddr in addresses:
        if upstream_proxy:
            try:
                return _connect_through_upstream(upstream_proxy, str(sockaddr[0]), port)
            except OSError as exc:
                last_error = exc
                continue
        upstream = socket.socket(family, socket.SOCK_STREAM)
        upstream.settimeout(_CONNECT_TIMEOUT_SEC)
        try:
            upstream.connect(sockaddr)
            upstream.settimeout(None)
            return upstream
        except OSError as exc:
            last_error = exc
            upstream.close()
    if upstream_proxy and not _is_ip_literal(host):
        try:
            return _connect_through_upstream(upstream_proxy, host, port)
        except OSError as exc:
            last_error = exc
    raise OSError(f"cannot connect to public destination: {last_error}")


def _connect_plain_http(host: str, port: int, upstream_proxy: str | None) -> socket.socket:
    if not upstream_proxy or port != 80:
        return _connect_public(host, port, upstream_proxy)
    last_error: OSError | None = None
    context = ssl.create_default_context()
    candidates = [str(sockaddr[0]) for _, sockaddr in _safe_addresses_doh(host, 443, upstream_proxy)]
    if not _is_ip_literal(host):
        candidates.append(host)
    for target in candidates:
        raw: socket.socket | None = None
        try:
            raw = _connect_through_upstream(upstream_proxy, target, 443)
            secured = context.wrap_socket(raw, server_hostname=host)
            secured.settimeout(None)
            return secured
        except (OSError, ssl.SSLError):
            last_error = OSError("certificate-verified HTTPS upgrade failed")
            if raw is not None:
                raw.close()
    raise OSError(f"cannot securely upgrade public HTTP destination: {last_error}")


def _read_head(client: socket.socket) -> tuple[bytes, bytes]:
    payload = bytearray()
    while b"\r\n\r\n" not in payload:
        chunk = client.recv(8192)
        if not chunk:
            raise ValueError("connection closed before proxy request headers")
        payload.extend(chunk)
        if len(payload) > _MAX_HEADER_BYTES:
            raise ValueError("proxy request headers exceed 64 KiB")
    head, body = bytes(payload).split(b"\r\n\r\n", 1)
    return head, body


def _send_with_backpressure(target: socket.socket, chunk: bytes) -> None:
    target.setblocking(True)
    target.settimeout(_RELAY_WRITE_TIMEOUT_SEC)
    try:
        target.sendall(chunk)
    finally:
        target.settimeout(None)
        target.setblocking(False)


def _relay(left: socket.socket, right: socket.socket, budget: "_Budget") -> None:
    selector = selectors.DefaultSelector()
    for endpoint in (left, right):
        endpoint.setblocking(False)
        selector.register(endpoint, selectors.EVENT_READ)
    last_activity = time.monotonic()
    try:
        while selector.get_map():
            events = selector.select(timeout=1.0)
            if not events:
                if time.monotonic() - last_activity >= _IDLE_TIMEOUT_SEC:
                    return
                continue
            for key, _ in events:
                source = key.fileobj
                target = right if source is left else left
                try:
                    chunk = source.recv(64 * 1024)
                except (BlockingIOError, ssl.SSLWantReadError, ssl.SSLWantWriteError):
                    continue
                except ConnectionResetError:
                    chunk = b""
                if not chunk:
                    selector.unregister(source)
                    with contextlib.suppress(OSError):
                        target.shutdown(socket.SHUT_WR)
                    continue
                budget.consume(len(chunk))
                _send_with_backpressure(target, chunk)
                last_activity = time.monotonic()
    finally:
        selector.close()


@dataclass
class _Budget:
    remaining: int
    lock: threading.Lock

    def consume(self, amount: int) -> None:
        with self.lock:
            if amount > self.remaining:
                raise PermissionError("session egress byte budget exhausted")
            self.remaining -= amount


def _reply(client: socket.socket, status: int, reason: str) -> None:
    res = _rust_call("rootless_vm_egress_format_reply", {"status": status, "reason": reason})
    client.sendall(base64.b64decode(res["reply_b64"]))


@contextlib.contextmanager
def _global_connection_slot(gate_dir: Path | None, limit: int):
    """Bound upstream tunnels across every VM sharing one private state root."""
    if gate_dir is None:
        yield
        return
    if not 1 <= limit <= 128:
        raise ValueError("global egress concurrency must be between 1 and 128")
    gate_dir.mkdir(mode=0o700, parents=False, exist_ok=True)
    info = gate_dir.lstat()
    if gate_dir.is_symlink() or not gate_dir.is_dir() or info.st_uid != os.getuid():
        raise PermissionError(f"unsafe egress gate directory: {gate_dir}")
    if info.st_mode & 0o077:
        raise PermissionError(f"egress gate directory is group/world accessible: {gate_dir}")
    directory_fd = os.open(
        gate_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | getattr(os, "O_NOFOLLOW", 0)
    )
    acquired: int | None = None
    try:
        flags = os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | getattr(os, "O_NOFOLLOW", 0)
        offset = (os.getpid() + threading.get_ident()) % limit
        while acquired is None:
            for index in range(limit):
                descriptor = os.open(
                    f"slot-{(offset + index) % limit:03d}.lock", flags, 0o600, dir_fd=directory_fd
                )
                try:
                    fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    acquired = descriptor
                except BlockingIOError:
                    continue
                finally:
                    if acquired != descriptor:
                        os.close(descriptor)
                break
            if acquired is None:
                time.sleep(0.05)
        yield
    finally:
        try:
            if acquired is not None:
                try:
                    fcntl.flock(acquired, fcntl.LOCK_UN)
                finally:
                    os.close(acquired)
        finally:
            os.close(directory_fd)


def _serve_client(
    client: socket.socket,
    token: str,
    budget: _Budget,
    upstream_proxy: str | None,
    gate_dir: Path | None,
    global_connections: int,
) -> None:
    upstream: socket.socket | None = None
    try:
        client.settimeout(_CONNECT_TIMEOUT_SEC)
        head, initial_body = _read_head(client)
        parsed = _rust_call(
            "rootless_vm_egress_parse_client_request",
            {"head_b64": base64.b64encode(head).decode("ascii"), "token": token},
        )
        if not parsed["auth_ok"]:
            client.sendall(base64.b64decode(parsed["reply_b64"]))
            return
        with _global_connection_slot(gate_dir, global_connections):
            if parsed["mode"] == "connect":
                upstream = _connect_public(parsed["host"], int(parsed["port"]), upstream_proxy)
                client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            else:
                upstream = _connect_plain_http(parsed["host"], int(parsed["port"]), upstream_proxy)
                request = base64.b64decode(parsed["forwarded_head_b64"]) + initial_body
                budget.consume(len(request))
                upstream.sendall(request)
                initial_body = b""
            if initial_body:
                budget.consume(len(initial_body))
                upstream.sendall(initial_body)
            client.settimeout(None)
            _relay(client, upstream, budget)
    except PermissionError as exc:
        with contextlib.suppress(OSError):
            _reply(client, 403, str(exc))
    except (OSError, UnicodeError, ValueError) as exc:
        with contextlib.suppress(OSError):
            _reply(client, 502, str(exc))
    finally:
        if upstream is not None:
            upstream.close()
        client.close()


def _child_main(listen_fd: int) -> int:
    config = json.loads(sys.stdin.buffer.readline(_MAX_HEADER_BYTES))
    if config.get("rust_cli"):
        _set_cli_bin(str(config["rust_cli"]))
    token = str(config["token"])
    max_bytes = int(config["max_bytes"])
    upstream_proxy = str(config["upstream_proxy"]) if config.get("upstream_proxy") else None
    gate_dir = Path(str(config["gate_dir"])) if config.get("gate_dir") else None
    global_connections = int(config.get("global_connections") or _GLOBAL_CONNECTIONS)
    if len(token) < 32 or max_bytes < 1024 * 1024:
        raise ValueError("invalid proxy startup configuration")
    listener = socket.socket(fileno=listen_fd)
    listener.settimeout(0.5)
    budget = _Budget(max_bytes, threading.Lock())
    slots = threading.BoundedSemaphore(_MAX_CONNECTIONS)
    stopping = threading.Event()

    def log_line(message: str) -> None:
        with contextlib.suppress(OSError):
            print(message, file=sys.stderr, flush=True)

    def stop_on_parent_close() -> None:
        original_ppid = os.getppid()
        while os.read(sys.stdin.fileno(), 4096):
            pass
        if os.getppid() == original_ppid:
            log_line("parent stdin closed but parent alive; continuing")
            return
        log_line("parent exited; stopping")
        stopping.set()

    threading.Thread(target=stop_on_parent_close, daemon=True).start()
    signal.signal(signal.SIGTERM, lambda *_: stopping.set())
    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    threading.stack_size(1024 * 1024)
    log_line(f"egress proxy listening pid={os.getpid()}")
    workers: set[threading.Thread] = set()
    try:
        while not stopping.is_set():
            try:
                client, _address = listener.accept()
            except socket.timeout:
                continue
            except OSError as exc:
                if exc.errno in (errno.EMFILE, errno.ENFILE, errno.ENOBUFS, errno.ENOMEM):
                    log_line(f"transient accept error: {exc!r}")
                    time.sleep(0.1)
                    continue
                log_line(f"accept loop exiting: {exc!r}")
                break
            peer_uid = -1
            with contextlib.suppress(OSError, struct.error):
                _, peer_uid, _ = struct.unpack(
                    "3i", client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
                )
            if peer_uid != os.getuid():
                client.close()
                continue
            if not slots.acquire(timeout=5.0):
                with contextlib.suppress(OSError):
                    _reply(client, 503, "Proxy Busy")
                client.close()
                continue

            def worker(connection: socket.socket) -> None:
                try:
                    _serve_client(
                        connection, token, budget, upstream_proxy, gate_dir, global_connections
                    )
                finally:
                    slots.release()

            thread = threading.Thread(target=worker, args=(client,), daemon=True)
            try:
                thread.start()
            except RuntimeError:
                slots.release()
                log_line("thread start failed; rejecting connection")
                with contextlib.suppress(OSError):
                    _reply(client, 503, "Proxy Busy")
                client.close()
                time.sleep(0.1)
                continue
            workers.add(thread)
            workers = {item for item in workers if item.is_alive()}
    finally:
        listener.close()
        for worker in workers:
            worker.join(timeout=2.0)
    return 0


class EgressProxy:
    """Lifecycle wrapper for the credential-free proxy subprocess."""

    guest_host = "10.0.2.100"
    guest_port = 3128

    def __init__(
        self,
        *,
        socket_path: Path,
        max_bytes: int = 4 * 1024**3,
        gate_dir: Path | None = None,
        global_connections: int = _GLOBAL_CONNECTIONS,
    ) -> None:
        self.max_bytes = int(max_bytes)
        self.global_connections = int(global_connections)
        plan = _rust_call(
            "rootless_vm_egress_proxy_init_plan",
            {
                "socket_path": str(socket_path),
                "max_bytes": self.max_bytes,
                "gate_dir": str(gate_dir) if gate_dir is not None else None,
                "global_connections": self.global_connections,
                "uid": os.getuid(),
                "home": str(Path.home()),
            },
        )
        self._upstream_proxy = next(
            (
                os.environ[name]
                for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy")
                if os.environ.get(name)
            ),
            None,
        )
        self.token = os.urandom(24).hex()
        self.gate_dir = Path(plan["gate_dir"]) if plan["gate_dir"] else None
        self.socket_path = Path(plan["socket_path"])
        parent = Path(plan["parent"])
        self._parent_fd: int | None = os.open(
            parent, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW
        )
        self.socket_reference = f"/proc/self/fd/{self._parent_fd}/{self.socket_path.name}"
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            self._listener.bind(self.socket_reference)
        except Exception:
            self._listener.close()
            os.close(self._parent_fd)
            self._parent_fd = None
            raise
        self.socket_path.chmod(0o600)
        self._listener.listen(_MAX_CONNECTIONS)
        self.process: subprocess.Popen[bytes] | None = None

    @property
    def proxy_url(self) -> str:
        return f"http://rootless:{self.token}@{self.guest_host}:{self.guest_port}"

    def start(self) -> None:
        if self.process is not None:
            raise RuntimeError("egress proxy already started")
        plan = _rust_call(
            "rootless_vm_egress_proxy_start_plan",
            {
                "python_executable": sys.executable,
                "script_path": str(Path(__file__).resolve()),
                "listen_fd": self._listener.fileno(),
                "socket_path": str(self.socket_path),
                "gate_dir": str(self.gate_dir) if self.gate_dir is not None else None,
                "token": self.token,
                "max_bytes": self.max_bytes,
                "upstream_proxy": self._upstream_proxy,
                "global_connections": self.global_connections,
                "rust_cli": _resolve_cli_bin(),
            },
        )
        self._log_path = Path(plan["log_path"])
        self._log_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        log_fd = os.open(self._log_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_CLOEXEC, 0o600)
        try:
            self.process = subprocess.Popen(
                plan["argv"],
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=log_fd,
                pass_fds=(self._listener.fileno(),),
                start_new_session=True,
                env={"PATH": os.defpath, "LANG": "C", "LC_ALL": "C"},
            )
        finally:
            os.close(log_fd)
        assert self.process.stdin is not None
        self.process.stdin.write(plan["config_line"].encode())
        self.process.stdin.flush()
        self._listener.close()
        time.sleep(0.05)
        if self.process.poll() is not None:
            stderr = (
                self._log_path.read_text(encoding="utf-8", errors="replace")
                if self._log_path.is_file()
                else ""
            )
            raise RuntimeError(f"egress proxy failed to start: {stderr.strip()}")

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
