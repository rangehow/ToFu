"""Persistent JSON-lines bridge to the pure-Rust `tofu-orchestration-cli` engine."""

from __future__ import annotations

import atexit
from collections.abc import Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-orchestration'
_BIN_NAME = 'tofu-orchestration-cli.exe' if sys.platform == 'win32' else 'tofu-orchestration-cli'

_lock = threading.Lock()
_explicit_bin = _cached_auto_bin = _daemon_bin = ''
_daemon_pid = _daemon_gen = _next_req_id = 0
_daemon_proc: subprocess.Popen | None = None


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc, _daemon_bin, _daemon_pid = None, '', 0


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


def daemon_generation() -> int: return _daemon_gen


def reset_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


def _rust_sources_mtime() -> float:
    latest = max((p.stat().st_mtime for p in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock') if p.is_file()), default=0.0)
    src = _RUST_DIR / 'src'
    if src.is_dir():
        latest = max([latest, *(p.stat().st_mtime for p in src.rglob('*.rs'))])
    return latest


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    for profile in ('release', 'debug'):
        cand = cache_dir / profile / _BIN_NAME
        if _is_fresh(cand, sources_mtime):
            return str(cand)
    return ''


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin:
        if _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ''
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-orchestration-cli-rust-cache-{repo_hash}'
    if fresh := _find_fresh_cached_binary(cache_dir, sources_mtime):
        _cached_auto_bin = fresh
        return fresh
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-orchestration-cli-build.lock'
    debug_cand = cache_dir / 'debug' / _BIN_NAME
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            if fresh := _find_fresh_cached_binary(cache_dir, sources_mtime):
                _cached_auto_bin = fresh
                return fresh
            proc = subprocess.run(
                [cargo, 'build', '--locked', '--offline', '--target-dir', str(cache_dir), '--bin', 'tofu-orchestration-cli'],
                cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_cand):
                _cached_auto_bin = str(debug_cand)
                return _cached_auto_bin
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-orchestration-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-orchestration-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _PKG_DIR / '_bin' / _BIN_NAME
    for cand in (
        bundled,
        _RUST_DIR / 'target' / 'release' / _BIN_NAME, _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'release' / _BIN_NAME, _REPO_ROOT / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_fresh(cand, sources_mtime):
            return str(cand)
    if built := _auto_build_cli():
        return built
    if shutil.which('cargo') is None:
        if on_path and _is_exec(Path(on_path)):
            return on_path
        if _is_exec(bundled):
            return str(bundled)
    raise RuntimeError('Rust tofu-orchestration-cli binary not found on PATH or in packages/tofu-orchestration/target')


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc, _daemon_proc, _daemon_bin, _daemon_pid = _daemon_proc, None, '', 0
    if proc is not None:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid = os.getpid()
    if _daemon_proc is not None and _daemon_pid == pid and _daemon_proc.poll() is None:
        return _daemon_proc
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc, _daemon_bin = None, ''
    binary = resolve_cli_bin()
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, 'jsonl'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, encoding='utf-8', bufsize=1,
    )
    _daemon_bin, _daemon_pid, _daemon_gen = binary, pid, _daemon_gen + 1
    return _daemon_proc


_I64_MIN, _I64_MAX = -(1 << 63), (1 << 63) - 1


def _json_safe(value: Any, *, _seen: set[int] | None = None) -> Any:
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return value if _I64_MIN <= value <= _I64_MAX else str(value)
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, (set, frozenset)):
        return [_json_safe(i, _seen=_seen) for i in sorted(value, key=repr)]
    if isinstance(value, (list, tuple, Mapping)):
        seen = _seen if _seen is not None else set()
        oid = id(value)
        if oid in seen:
            return {} if isinstance(value, Mapping) else []
        seen.add(oid)
        try:
            if isinstance(value, Mapping):
                return {(k if isinstance(k, str) else str(k)): _json_safe(v, _seen=seen) for k, v in value.items()}
            return [_json_safe(i, _seen=seen) for i in value]
        finally:
            seen.discard(oid)
    return str(value)


def _sanitize_utf8(value: Any) -> Any:
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, list):
        return [_sanitize_utf8(i) for i in value]
    if isinstance(value, dict):
        return {(_sanitize_utf8(k) if isinstance(k, str) else k): _sanitize_utf8(v) for k, v in value.items()}
    return value


def _raise_rpc_error(op: str, resp: dict[str, Any]) -> None:
    kind = resp.get('error_kind') or ''
    msg = resp.get('error') or f'Rust orchestration op {op} failed'
    if kind == 'bad_request':
        from lib.error_envelope import BadRequest
        raise BadRequest(msg, field=resp.get('field'))
    if kind == 'value_error':
        raise ValueError(msg)
    if kind == 'flow_execution_error':
        from lib.orchestration.graph import FlowExecutionError
        raise FlowExecutionError(msg)
    if kind == 'flow_event_delivery_error':
        from lib.orchestration.graph import FlowEventDeliveryError
        raise FlowEventDeliveryError(msg)
    if kind == 'recovery_refused':
        from lib.orchestration.execution_journal import RecoveryRefused
        raise RecoveryRefused(msg)
    if kind == 'run_recovery_error':
        from lib.orchestration.errors import RunRecoveryError
        raise RunRecoveryError(msg)
    if kind == 'storage_protocol_error':
        from lib.storage.errors import StorageError
        raise StorageError('database_protocol_error', msg)
    raise RuntimeError(msg)


def call(op: str, payload: dict[str, Any], *, retry: bool = True, strict_json: bool = False) -> Any:
    global _next_req_id
    body = payload if strict_json else _json_safe(payload)
    attempts = 2 if retry else 1
    for attempt in range(attempts):
        with _lock:
            _next_req_id += 1
            req_id = _next_req_id
        frame = {'id': req_id, 'op': op, 'payload': body}
        line = json.dumps(frame, ensure_ascii=False, allow_nan=False)
        try:
            line.encode('utf-8')
        except UnicodeEncodeError:
            line = json.dumps(_sanitize_utf8(frame), ensure_ascii=False, allow_nan=False)
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(line + '\n')
                proc.stdin.flush()
                raw = proc.stdout.readline()
            except (BrokenPipeError, OSError):
                _close_daemon_locked()
                if attempt + 1 < attempts:
                    continue
                raise
            if not raw:
                _close_daemon_locked()
                if attempt + 1 < attempts:
                    continue
                raise RuntimeError(f'tofu-orchestration-cli exited while executing op={op}')
        resp = json.loads(raw)
        if not resp.get('ok'):
            _raise_rpc_error(op, resp)
        return resp.get('result')
    raise RuntimeError(f'tofu-orchestration-cli failed for op={op}')


bridge = sys.modules[__name__]
