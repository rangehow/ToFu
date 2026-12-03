"""Persistent JSON-lines bridge to the pure-Rust `tofu-tasks-core-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-tasks-core-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/tasks_pkg/_bin/tofu-tasks-core-cli`).
  4. Package build outputs (`packages/tofu-tasks-core/target/{release,debug}/tofu-tasks-core-cli`).
  5. Initial `PATH` lookup captured at import time.
  6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-tasks-core-cli`
     when `cargo` and `packages/tofu-tasks-core/Cargo.toml` are present.

Concurrency & GC safety:
  - `_lock` is held STRICTLY around pipe `write`/`flush`/`readline` (and daemon lifecycle),
    NEVER across `json.dumps` / `json.loads` or sanitization.
  - Stdlib `json.dumps` / `json.loads` are bound at import time so monkeypatching `json` in
    tests never breaks internal RPC framing.
  - Never calls the bridge from `__del__`.
  - Fork-safe: checks `os.getpid()` before reusing a daemon handle.
  - Fails closed with `RuntimeError` if no Rust binary is available — zero Python fallback.
  - Zero new environment variables and zero `dict(os.environ)`.
"""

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

from lib.log import get_logger

logger = get_logger(__name__)

_TASKS_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _TASKS_PKG_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-tasks-core'
_BIN_NAME = (
    'tofu-tasks-core-cli.exe'
    if sys.platform == 'win32'
    else 'tofu-tasks-core-cli'
)

# Bind stdlib JSON codecs and subprocess Popen at import time so internal Rust
# IPC framing is unaffected when callers or tests monkeypatch `json` or
# `subprocess`. Pre-allocate one immutable JSONEncoder so hot-path IPC never
# constructs transient JSONEncoder instances per call.
_JSON_ENCODER = json.JSONEncoder(ensure_ascii=False, allow_nan=False)
_JSON_DUMPS = _JSON_ENCODER.encode
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen

_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-tasks-core-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_mtime: float = 0.0
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen | None = None
_next_req_id = 0

_I64_MIN = -(1 << 63)
_I64_MAX = (1 << 63) - 1


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def reset_daemon() -> None:
    """Terminate the current persistent daemon so the next call respawns it."""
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
    """Override the `tofu-tasks-core-cli` executable path programmatically."""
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
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-tasks-core-cli-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-tasks-core-build.lock'
    debug_candidate = cache_dir / 'debug' / _BIN_NAME
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            # Re-check after acquiring the cross-process lock so parallel
            # workers in a cold checkout never run duplicate cargo builds.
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
                    'tofu-tasks-core-cli',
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
                '[TasksCoreRustBridge] cargo build failed (rc=%s): %s',
                proc.returncode,
                (proc.stderr or '')[-400:],
            )
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-tasks-core-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-tasks-core-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-tasks-core-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _TASKS_PKG_DIR / '_bin' / _BIN_NAME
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
        'Rust tofu-tasks-core-cli binary not found on PATH or in '
        'packages/tofu-tasks-core/target'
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
                '[TasksCoreRustBridge] graceful daemon shutdown failed: %s',
                exc,
            )
            try:
                proc.kill()
            except OSError as kill_exc:
                logger.debug(
                    '[TasksCoreRustBridge] daemon kill failed: %s',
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


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust tasks-core op {op} failed')
    if error_type == 'ContinueToolHistoryProtocolError':
        from lib.tasks_pkg.message_builder._tool_history import ContinueToolHistoryProtocolError
        raise ContinueToolHistoryProtocolError(message)
    if error_type == 'WorkspaceBindingError':
        from lib.tasks_pkg.workspace_delivery import WorkspaceBindingError
        raise WorkspaceBindingError(message)
    if error_type == 'StorageError':
        from lib.storage.errors import StorageError
        raise StorageError(str(resp.get('code') or 'database_unavailable'), message)
    if error_type == 'UnknownWorkspaceRootError':
        from lib.project_mod.config import UnknownWorkspaceRootError
        raise UnknownWorkspaceRootError(message)
    if error_type == 'TypeError':
        raise TypeError(message)
    if error_type == 'KeyError':
        raise KeyError(message)
    if error_type == 'RuntimeError':
        raise RuntimeError(message)
    raise ValueError(message)


def _encode_frame(req_id: int, op: str, body: dict[str, Any], *, strict: bool = False) -> str:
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
) -> Any:
    """Internal RPC dispatch hook (allows test spies across bound call imports).

    `_lock` is NEVER held across `json.dumps` / `json.loads` / `sanitize_json`.
    """
    global _next_req_id
    body = sanitize_json(payload) if sanitize and payload is not None else (payload or {})
    raw = ''
    for attempt in range(2):
        with _lock:
            _next_req_id += 1
            req_id = _next_req_id
        # Encode OUTSIDE _lock so GC / serialization never deadlocks `_lock`.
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
                    f'tofu-tasks-core-cli exited while executing op={op}'
                )
        # Decode OUTSIDE _lock so GC during `json.loads` never deadlocks `_lock`.
        resp = _JSON_LOADS(raw)
        if not resp.get('ok'):
            _raise_rpc_error(resp, op)
        return resp.get('result')
    raise RuntimeError(f'tofu-tasks-core-cli failed for op={op}')


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = False,
) -> Any:
    """Execute one pure-Rust `tofu-tasks-core-cli jsonl` operation."""
    return _dispatch(op, payload, sanitize=sanitize, strict=strict)


bridge = sys.modules[__name__]
