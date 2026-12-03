"""Stdlib-only, fork-safe, GC-safe, Green-Spine-hardened JSONL bridge to `tofu-ops-tools-cli`.

Shared by `tofu_db`, `tofu_workers`, `desktop`, `android`, and pure-logic `scripts/`:
  * 100% Python stdlib imports ONLY (zero `lib.*` or third-party deps).
  * Zero side effects on import (lazy daemon startup on first actual RPC call only).
  * Zero new environment variables (`scripts/check_config_knobs.py` clean).
  * Repo-hashed `sha256(_RUST_DIR)[:12]` auto-build cache + `fcntl.flock` +
    `_rust_sources_mtime()` freshness check on ALL candidate binaries.
  * `_lock` is held STRICTLY around pipe `stdin.write`/`flush`/`stdout.readline`
    and daemon lifecycle ONLY — NEVER across `_JSON_DUMPS` or `_JSON_LOADS`.
  * Stdlib codecs and `subprocess.Popen` bound at import time.
  * Fork-safe via `os.register_at_fork(after_in_child=_reset_after_fork)`.
  * Zero `__del__` methods; fail-closed `RuntimeError` when binary is absent.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
import hashlib
import itertools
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

try:
    import fcntl as _fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    _fcntl = None  # type: ignore[assignment]

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-ops-tools'
_IMPORT_PLATFORM = sys.platform
_BIN_NAME = 'tofu-ops-tools-cli.exe' if sys.platform == 'win32' else 'tofu-ops-tools-cli'

_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen

_REQ_COUNTER = itertools.count(1)
_lock = threading.Lock()
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None


def daemon_generation() -> int:
    return _daemon_gen


def daemon_pid() -> int | None:
    with _lock:
        if _daemon_proc is not None and _daemon_pid == os.getpid() and _daemon_proc.poll() is None:
            return _daemon_proc.pid
        return None


def _is_exec(path: Path) -> bool:
    try:
        return path.is_file() and os.access(path, os.X_OK)
    except OSError:
        return False


def _rust_sources_mtime() -> float:
    latest = 0.0
    for candidate in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock'):
        try:
            if candidate.is_file():
                latest = max(latest, candidate.stat().st_mtime)
        except OSError:
            pass
    src_dir = _RUST_DIR / 'src'
    if src_dir.is_dir():
        for path in src_dir.rglob('*.rs'):
            try:
                latest = max(latest, path.stat().st_mtime)
            except OSError:
                pass
    return latest


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


def reset_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _which(name: str) -> str | None:
    try:
        return shutil.which(name)
    except AttributeError:
        saved = sys.platform
        try:
            sys.platform = _IMPORT_PLATFORM
            return shutil.which(name)
        finally:
            sys.platform = saved


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin and _is_fresh(Path(_cached_auto_bin), sources_mtime):
        return _cached_auto_bin
    _cached_auto_bin = ''
    cargo = _which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-ops-tools-cli-cache-{repo_hash}'
    candidate = cache_dir / 'debug' / _BIN_NAME
    if _is_fresh(candidate, sources_mtime):
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    try:
        cache_dir.mkdir(parents=True, exist_ok=True)
    except OSError:
        return ''
    lock_path = cache_dir / '.build.lock'
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        if _fcntl is not None:
            _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_EX)
        try:
            sources_mtime = _rust_sources_mtime()
            if _is_fresh(candidate, sources_mtime):
                _cached_auto_bin = str(candidate)
                return _cached_auto_bin
            proc = subprocess.run(
                [
                    cargo,
                    'build',
                    '--locked',
                    '--offline',
                    '--target-dir',
                    str(cache_dir),
                    '--bin',
                    'tofu-ops-tools-cli',
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(candidate):
                _cached_auto_bin = str(candidate)
                return _cached_auto_bin
            return ''
        finally:
            if _fcntl is not None:
                _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-ops-tools-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime = _rust_sources_mtime()
    on_path = _which('tofu-ops-tools-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _PKG_DIR / '_bin' / _BIN_NAME
    if _is_fresh(bundled, sources_mtime):
        return str(bundled)
    for candidate in (
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError(
        'Rust tofu-ops-tools-cli binary not found on PATH or in packages/tofu-ops-tools/target'
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc = _daemon_proc
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0
    if proc is not None:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except (OSError, subprocess.SubprocessError):
            try:
                proc.kill()
            except OSError:
                pass


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen[str]:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid = os.getpid()
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
        and _daemon_bin
        and (not _explicit_bin or _daemon_bin == os.fspath(Path(_explicit_bin).expanduser()))
    ):
        return _daemon_proc
    binary = resolve_cli_bin()
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc = None
        _daemon_bin = ''
        _daemon_pid = 0
    _close_daemon_locked()
    _daemon_proc = _SUBPROCESS_POPEN(
        [binary, 'jsonl'],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        encoding='utf-8',
        bufsize=1,
    )
    _daemon_bin = binary
    _daemon_pid = pid
    _daemon_gen += 1
    return _daemon_proc


def sanitize_json(value: Any, _seen: set[int] | None = None) -> Any:
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, os.PathLike):
        return os.fspath(value)
    if isinstance(value, (list, tuple, set, frozenset)):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None
        seen.add(obj_id)
        try:
            return [sanitize_json(item, seen) for item in value]
        finally:
            seen.discard(obj_id)
    if isinstance(value, Mapping):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None
        seen.add(obj_id)
        try:
            return {
                (k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)): sanitize_json(v, seen)
                for k, v in value.items()
            }
        finally:
            seen.discard(obj_id)
    return None


def _encode_request(op: str, payload: dict[str, Any] | None, *, sanitize: bool, strict: bool) -> str:
    body = sanitize_json(payload) if sanitize and payload is not None else (payload or {})
    frame = {'id': next(_REQ_COUNTER), 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
        return line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return _JSON_DUMPS(sanitize_json(frame), ensure_ascii=False, allow_nan=False)


class RustRpcError(RuntimeError):
    def __init__(self, error_type: str, message: str, extra: dict[str, Any] | None = None) -> None:
        super().__init__(message)
        self.error_type = error_type
        self.message = message
        self.extra = extra or {}


_ERROR_MAP: dict[str, type[Exception]] = {
    'ValueError': ValueError,
    'TypeError': TypeError,
    'KeyError': KeyError,
    'RuntimeError': RuntimeError,
    'PermissionError': PermissionError,
    'LookupError': LookupError,
    'FileNotFoundError': FileNotFoundError,
    'OverflowError': OverflowError,
    'OSError': OSError,
}


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = str(resp.get('error_type') or 'ValueError')
    message = str(resp.get('error') or f'Rust ops_tools op {op} failed')
    exc_cls = _ERROR_MAP.get(error_type)
    if exc_cls is not None:
        raise exc_cls(message)
    extra = {k: v for k, v in resp.items() if k not in {'ok', 'id', 'error', 'error_type'}}
    raise RustRpcError(error_type, message, extra)


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = True,
) -> Any:
    """Execute one pure-Rust `tofu-ops-tools-cli jsonl` operation."""
    wire = _encode_request(op, payload, sanitize=sanitize, strict=strict) + '\n'
    raw = ''
    with _lock:
        for attempt in range(2):
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(wire)
                proc.stdin.flush()
                raw = proc.stdout.readline()
            except (BrokenPipeError, OSError):
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise
            if not raw:
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise RuntimeError(f'tofu-ops-tools-cli exited while executing op={op}')
            break
    if not raw:
        raise RuntimeError(f'tofu-ops-tools-cli failed for op={op}')
    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
