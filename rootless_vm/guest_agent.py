"""Bounded client for the QEMU Guest Agent virtio-serial protocol."""

from __future__ import annotations

import base64
import contextlib
import os
import socket
import threading
import time
import uuid
from dataclasses import dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .unix_socket import connect_unix_socket

_MAX_RESPONSE_BYTES = 24 * 1024 * 1024
_FILE_CHUNK_BYTES = 128 * 1024


def _remaining_transfer_time(deadline: float, label: str) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError(f"guest file {label} exceeded its total time limit")
    return max(0.05, remaining)


class GuestAgentError(RuntimeError):
    """Raised when an untrusted guest returns an invalid or failed response."""


@dataclass(frozen=True)
class GuestExecResult:
    stdout: bytes
    stderr: bytes
    return_code: int
    stdout_truncated: bool = False
    stderr_truncated: bool = False


class GuestAgent:
    """Synchronous QGA client with timeouts and response-size limits."""

    def __init__(self, socket_path: Path):
        self.socket_path = socket_path
        self._lock = threading.Lock()

    @staticmethod
    def _read_response(stream) -> dict:
        raw = stream.readline(_MAX_RESPONSE_BYTES + 1)
        raw_b64 = base64.b64encode(raw).decode("ascii") if 0 < len(raw) <= _MAX_RESPONSE_BYTES else ""
        return dict(_rust_call("rootless_vm_qga_parse_response", {"raw_len": len(raw), "raw_b64": raw_b64}))

    def request(self, command: str, arguments: dict[str, object] | None = None, *, timeout: float = 10.0) -> object:
        request_id = uuid.uuid4().hex
        sync_value = int.from_bytes(os.urandom(8), "big") & ((1 << 63) - 1)
        frames = _rust_call("rootless_vm_qga_build_frames", {"command": command, "arguments": arguments, "request_id": request_id, "sync_value": sync_value}, sanitize=True)
        deadline = time.monotonic() + timeout
        with self._lock, socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.settimeout(timeout)
            connect_unix_socket(client, self.socket_path)
            stream = client.makefile("rwb", buffering=0)
            stream.write(b"\xff" + frames["sync_json"].encode("utf-8") + b"\n")
            while True:
                client.settimeout(max(0.05, deadline - time.monotonic()))
                if self._read_response(stream).get("return") == sync_value:
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError("timed out synchronizing guest-agent channel")
            stream.write(frames["cmd_json"].encode("utf-8") + b"\n")
            while True:
                client.settimeout(max(0.05, deadline - time.monotonic()))
                response = self._read_response(stream)
                if response.get("id") != request_id:
                    if time.monotonic() >= deadline:
                        raise TimeoutError(f"timed out waiting for guest-agent {command}")
                    continue
                if "error" in response:
                    raise GuestAgentError(f"guest-agent {command} failed: {response['error']}")
                return response.get("return")

    def wait_ready(self, *, timeout: float = 60.0) -> None:
        deadline, last_error = time.monotonic() + timeout, None
        time.sleep(min(1.0, timeout))
        while time.monotonic() < deadline:
            try:
                self.request("guest-ping", timeout=min(10.0, deadline - time.monotonic()))
                return
            except (OSError, TimeoutError, GuestAgentError) as exc:
                last_error = exc
                time.sleep(min(0.25, max(0.0, deadline - time.monotonic())))
        raise TimeoutError(f"guest-agent did not become ready: {last_error}")

    def execute(self, command: str, *, timeout: float = 120.0, env: dict[str, str] | None = None) -> GuestExecResult:
        arguments = _rust_call("rootless_vm_qga_exec_arguments", {"command": command, "env": env})
        started = self.request("guest-exec", arguments, timeout=min(timeout, 10.0))
        if not isinstance(started, dict) or not isinstance(started.get("pid"), int):
            raise GuestAgentError(f"invalid guest-exec response: {started!r}")
        pid, deadline = started["pid"], time.monotonic() + timeout
        while True:
            if time.monotonic() >= deadline:
                raise TimeoutError(f"guest command timed out after {timeout}s")
            status = self.request("guest-exec-status", {"pid": pid}, timeout=min(5.0, deadline - time.monotonic()))
            dec = _rust_call("rootless_vm_qga_decode_exec_status", {"status": status}, sanitize=True)
            if dec["exited"]:
                return GuestExecResult(
                    stdout=base64.b64decode(dec["stdout_b64"]), stderr=base64.b64decode(dec["stderr_b64"]),
                    return_code=int(dec["return_code"]), stdout_truncated=bool(dec["stdout_truncated"]),
                    stderr_truncated=bool(dec["stderr_truncated"]),
                )
            time.sleep(0.05)

    def _close_handle(self, handle: int, deadline: float) -> None:
        self.request("guest-file-close", {"handle": handle}, timeout=max(0.05, min(5.0, deadline - time.monotonic())))

    def upload(self, source: Path, target: str, *, timeout: float = 1200.0) -> None:
        source = Path(_rust_call("rootless_vm_qga_validate_upload_start", {"source": str(source), "timeout": timeout, "home": str(Path.home())})["source"])
        deadline = time.monotonic() + timeout
        handle = self.request("guest-file-open", {"path": target, "mode": "w"}, timeout=_remaining_transfer_time(deadline, "upload"))
        if not isinstance(handle, int):
            raise GuestAgentError(f"invalid guest-file-open response: {handle!r}")
        try:
            with source.open("rb") as stream:
                for chunk in iter(lambda: stream.read(_FILE_CHUNK_BYTES), b""):
                    res = self.request("guest-file-write", {"handle": handle, "buf-b64": base64.b64encode(chunk).decode()}, timeout=_remaining_transfer_time(deadline, "upload"))
                    if not isinstance(res, dict) or res.get("count") != len(chunk):
                        raise GuestAgentError(f"short guest file write: {res!r}")
            self.request("guest-file-flush", {"handle": handle}, timeout=_remaining_transfer_time(deadline, "upload"))
        except BaseException:
            with contextlib.suppress(Exception):
                self._close_handle(handle, deadline)
            raise
        else:
            self._close_handle(handle, deadline)

    def download(self, source: str, target: Path, *, max_bytes: int = 64 * 1024 * 1024, timeout: float = 1200.0) -> None:
        if timeout <= 0:
            raise ValueError("download timeout must be positive")
        deadline = time.monotonic() + timeout
        handle = self.request("guest-file-open", {"path": source, "mode": "r"}, timeout=_remaining_transfer_time(deadline, "download"))
        if not isinstance(handle, int):
            raise GuestAgentError(f"invalid guest-file-open response: {handle!r}")
        target = target.expanduser().resolve()
        target.parent.mkdir(parents=True, exist_ok=True)
        total = 0
        try:
            with target.open("xb") as stream:
                while True:
                    res = self.request("guest-file-read", {"handle": handle, "count": _FILE_CHUNK_BYTES}, timeout=_remaining_transfer_time(deadline, "download"))
                    dec = _rust_call("rootless_vm_qga_decode_read_chunk", {"result": res, "total": total, "max_bytes": max_bytes}, sanitize=True)
                    total = int(dec["new_total"])
                    stream.write(base64.b64decode(dec["chunk_b64"]))
                    if dec["eof"]:
                        break
        except BaseException:
            target.unlink(missing_ok=True)
            with contextlib.suppress(Exception):
                self._close_handle(handle, deadline)
            raise
        else:
            self._close_handle(handle, deadline)
