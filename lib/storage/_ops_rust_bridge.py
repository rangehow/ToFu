"""Persistent JSON-lines bridge to the pure-Rust `tofu-storage-ops-cli` engine.

100% Python standard library only, with ZERO side effects on import so early
storage startup and `tests/meta/test_storage_execution_import_boundary.py` stay
strictly isolated from the execution layer.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-storage-ops-cli` on `PATH` (`shutil.which`) when fresh against Rust sources.
  3. Bundled sibling executable (`lib/storage/_bin/tofu-storage-ops-cli`) when fresh.
  4. Package build outputs (`packages/tofu-storage-ops/target/{release,debug}/tofu-storage-ops-cli`)
     and repo root `target/{release,debug}/tofu-storage-ops-cli` when fresh.
  5. Initial `PATH` lookup captured on first lookup when fresh.
  6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-storage-ops-cli`
     serialized with `fcntl.flock` in a repo-hashed temp cache directory.

Concurrency & GC safety:
  - `_lock` is held STRICTLY around pipe `write`/`flush`/`readline` and daemon
    lifecycle ONLY — NEVER across `_JSON_DUMPS` / `_JSON_LOADS` / `sanitize_json`.
  - Stdlib JSON codecs and `subprocess.Popen` are bound at import time so
    monkeypatching `json` or `subprocess` in tests never breaks internal IPC.
  - Never calls the bridge from `__del__`.
  - Fork-safe via `os.register_at_fork(after_in_child=_reset_after_fork)` and PID checks.
  - Zero new environment variables and zero Python fallbacks (fails closed with
    `RuntimeError` when no executable Rust binary is available).
"""

from __future__ import annotations

import atexit
from collections.abc import Callable, Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
import json
import logging
import math
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any

logger = logging.getLogger(__name__)

_STORAGE_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _STORAGE_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-storage-ops'
_BIN_NAME = (
    'tofu-storage-ops-cli.exe'
    if sys.platform == 'win32'
    else 'tofu-storage-ops-cli'
)

# Bind stdlib JSON codecs and subprocess Popen at import time so internal Rust
# IPC framing is unaffected when callers or tests monkeypatch `json` or
# `subprocess`.
_JSON_ENCODER = json.JSONEncoder(ensure_ascii=False, allow_nan=False)
_JSON_DUMPS = _JSON_ENCODER.encode
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen
_OS_ACCESS = os.access

_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str | None = None
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_mtime: float = 0.0
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen | None = None
_next_req_id = 0

_I64_MIN = -(1 << 63)
_I64_MAX = (1 << 63) - 1


class StorageOpsRpcError(RuntimeError):
    """Structured domain error returned by `tofu-storage-ops-cli`."""

    def __init__(
        self,
        error_type: str,
        message: str,
        *,
        code: str | None = None,
        details: Any = None,
    ) -> None:
        super().__init__(message)
        self.error_type = error_type
        self.message = message
        self.code = code
        self.details = details


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def daemon_pid() -> int | None:
    """PID of the currently running persistent Rust daemon, or None."""
    with _lock:
        if (
            _daemon_proc is not None
            and _daemon_pid == os.getpid()
            and _daemon_proc.poll() is None
        ):
            return _daemon_proc.pid
        return None


def reset_daemon() -> None:
    """Terminate the current persistent daemon so the next call respawns it."""
    with _lock:
        _close_daemon_locked()


def _is_exec(path: Path) -> bool:
    return path.is_file() and _OS_ACCESS(path, os.X_OK)


def _which_exec(name: str) -> str | None:
    found = shutil.which(name)
    if found and Path(found).name == name:
        return found
    if not found and os.access is _OS_ACCESS:
        return None
    for directory in os.get_exec_path():
        if not directory:
            continue
        candidate = Path(directory) / name
        if _is_exec(candidate):
            return str(candidate)
    return None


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
    latest = 0.0
    for candidate in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock'):
        if candidate.is_file():
            latest = max(latest, candidate.stat().st_mtime)
    src_dir = _RUST_DIR / 'src'
    if src_dir.is_dir():
        for path in src_dir.rglob('*.rs'):
            latest = max(latest, path.stat().st_mtime)
    return latest


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-storage-ops-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    for profile in ('release', 'debug'):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    return ''


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin:
        if _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ''
    cargo = _which_exec('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-storage-ops-cli-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-storage-ops-build.lock'
    debug_candidate = cache_dir / 'debug' / _BIN_NAME
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
            if fresh:
                _cached_auto_bin = fresh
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
                    'tofu-storage-ops-cli',
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            logger.warning(
                '[StorageOpsRustBridge] cargo build failed (rc=%s): %s',
                proc.returncode,
                (proc.stderr or '')[-400:],
            )
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-storage-ops-cli` executable path or fail closed."""
    global _initial_path_bin
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-storage-ops-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = _which_exec('tofu-storage-ops-cli')
    if _initial_path_bin is None:
        _initial_path_bin = on_path or ''
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _STORAGE_DIR / '_bin' / _BIN_NAME
    for candidate in (
        bundled,
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'release' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    if _initial_path_bin and _is_fresh(Path(_initial_path_bin), sources_mtime):
        return _initial_path_bin
    built = _auto_build_cli()
    if built:
        return built
    if shutil.which('cargo') is None:
        if on_path and _is_exec(Path(on_path)):
            return on_path
        if _is_exec(bundled):
            return str(bundled)
    raise RuntimeError(
        'Rust tofu-storage-ops-cli binary not found on PATH or in '
        'packages/tofu-storage-ops/target'
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid
    proc = _daemon_proc
    pid = _daemon_pid
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_mtime = 0.0
    _daemon_pid = 0
    if proc is not None and pid == os.getpid():
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except (OSError, subprocess.SubprocessError) as exc:
            logger.debug(
                '[StorageOpsRustBridge] graceful daemon shutdown failed: %s',
                exc,
            )
            try:
                proc.kill()
            except OSError as kill_exc:
                logger.debug(
                    '[StorageOpsRustBridge] daemon kill failed: %s',
                    kill_exc,
                )


def _reset_after_fork() -> None:
    """Discard inherited parent lock and daemon pipes in forked child processes."""
    global _lock, _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_mtime = 0.0
    _daemon_pid = 0


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid, _daemon_gen
    pid = os.getpid()
    binary = resolve_cli_bin()
    try:
        bin_mtime = Path(binary).stat().st_mtime
    except OSError:
        bin_mtime = 0.0
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
        and _daemon_mtime == bin_mtime
    ):
        return _daemon_proc
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc = None
        _daemon_bin = ''
        _daemon_mtime = 0.0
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
    _daemon_mtime = bin_mtime
    _daemon_pid = pid
    _daemon_gen += 1
    return _daemon_proc


def sanitize_json(value: Any, _seen: set[int] | None = None) -> Any:
    """Convert non-JSON Python values cleanly into finite UTF-8 JSON values."""
    if value is None or isinstance(value, bool):
        return value
    if isinstance(value, int):
        if _I64_MIN <= value <= _I64_MAX:
            return value
        return str(value)
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, (list, tuple, set, frozenset)):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None
        seen.add(obj_id)
        try:
            items = sorted(value, key=str) if isinstance(value, (set, frozenset)) else value
            return [sanitize_json(item, seen) for item in items]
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
                (k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)):
                sanitize_json(v, seen)
                for k, v in value.items()
            }
        finally:
            seen.discard(obj_id)
    return str(value).encode('utf-8', 'replace').decode('utf-8')


_ErrorMapper = Callable[[str, str, str | None, Any], Exception | None]


def _raise_rpc_error(
    resp: dict[str, Any],
    op: str,
    error_mapper: _ErrorMapper | None = None,
) -> None:
    error_type = str(resp.get('error_type') or 'ValueError')
    message = str(resp.get('error') or f'Rust storage-ops op {op} failed')
    code = resp.get('code')
    code_str = str(code) if code is not None else None
    details = resp.get('details')
    if error_mapper is not None:
        mapped = error_mapper(error_type, message, code_str, details)
        if mapped is not None:
            raise mapped
    if error_type == 'ValueError':
        raise ValueError(message)
    if error_type == 'TypeError':
        raise TypeError(message)
    if error_type == 'KeyError':
        raise KeyError(message)
    if error_type == 'PermissionError':
        raise PermissionError(message)
    if error_type == 'OSError':
        raise OSError(message)
    if error_type == 'RuntimeError':
        raise RuntimeError(message)
    raise StorageOpsRpcError(error_type, message, code=code_str, details=details)


def _encode_frame(
    req_id: int,
    op: str,
    body: dict[str, Any],
    *,
    strict: bool = False,
) -> str:
    frame = {'id': req_id, 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame)
        line.encode('utf-8')
        return line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return _JSON_DUMPS(sanitize_json(frame))


def _dispatch(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = False,
    error_mapper: _ErrorMapper | None = None,
) -> Any:
    """Internal RPC dispatch hook (allows test spies across bound call imports).

    `_lock` is NEVER held across `_JSON_DUMPS` / `_JSON_LOADS` / `sanitize_json`.
    """
    global _next_req_id
    body = sanitize_json(payload) if sanitize and payload is not None else (payload or {})
    raw = ''
    for attempt in range(2):
        with _lock:
            _next_req_id += 1
            req_id = _next_req_id
        # Encode OUTSIDE `_lock` so GC / serialization never deadlocks `_lock`.
        line = _encode_frame(req_id, op, body, strict=strict)
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(line + '\n')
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
                raise RuntimeError(
                    f'tofu-storage-ops-cli exited while executing op={op}'
                )
        # Decode OUTSIDE `_lock` so GC during `_JSON_LOADS` never deadlocks `_lock`.
        resp = _JSON_LOADS(raw)
        if not resp.get('ok'):
            _raise_rpc_error(resp, op, error_mapper=error_mapper)
        return resp.get('result')
    raise RuntimeError(f'tofu-storage-ops-cli failed for op={op}')


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = False,
    error_mapper: _ErrorMapper | None = None,
) -> Any:
    """Execute one pure-Rust `tofu-storage-ops-cli jsonl` operation."""
    return _dispatch(
        op,
        payload,
        sanitize=sanitize,
        strict=strict,
        error_mapper=error_mapper,
    )


bridge = sys.modules[__name__]
