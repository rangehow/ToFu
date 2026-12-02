"""Persistent JSON-lines bridge to the pure-Rust `tofu-server-platform-cli` engine.

Shared across `lib/server/`, `lib/http_transport/`, `lib/logging_pkg/`,
`lib/production/`, `lib/local_serve/`, and `lib/runtime/`.

Invariants:
  - 100% Python stdlib-only with ZERO side effects on import (safe for early
    boot imports from `lib/logging_pkg/` and `lib/runtime/`).
  - Discovery order (zero new environment variables):
      1. Explicit programmatic override via `set_cli_bin(path)`.
      2. `tofu-server-platform-cli` on `PATH` (`shutil.which`) if fresh.
      3. Bundled sibling executable (`lib/runtime/_bin/tofu-server-platform-cli`) if fresh.
      4. Package build outputs (`packages/tofu-server-platform/target/{release,debug}/...`) if fresh.
      5. Initial `PATH` lookup captured lazily on first resolution if fresh.
      6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-server-platform-cli`
         with repo-hashed cache + `fcntl.flock` + `_rust_sources_mtime()` freshness check.
  - Concurrency & GC safety:
      - `_lock` is held STRICTLY around pipe `write`/`flush`/`readline` and daemon
        lifecycle ONLY — NEVER across `_JSON_DUMPS` / `_JSON_LOADS` / `sanitize_json`.
      - Stdlib `json.dumps` / `json.loads` / `subprocess.Popen` are bound at import time.
      - Never defines or invokes bridge inside `__del__`.
      - Fork-safe via `os.register_at_fork(after_in_child=...)` + PID guard.
  - Zero Python fallbacks: fails closed with `RuntimeError` when binary is unavailable.
  - Zero new environment variables (`os.environ` / `os.getenv` never accessed).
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

_RUNTIME_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _RUNTIME_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-server-platform'
_BIN_NAME = (
    'tofu-server-platform-cli.exe'
    if sys.platform == 'win32'
    else 'tofu-server-platform-cli'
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
_initial_path_bin: str | None = None
_cached_auto_bin: str = ''
_last_build_error: str = ''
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


def daemon_pid() -> int | None:
    """Return the active persistent Rust daemon OS PID, if running."""
    with _lock:
        if _daemon_proc is not None and _daemon_proc.poll() is None:
            return _daemon_proc.pid
        return None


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
    """Override the `tofu-server-platform-cli` executable path programmatically."""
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
    global _cached_auto_bin, _last_build_error
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin:
        if _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ''
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-server-platform-cli-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-server-platform-build.lock'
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
                    'tofu-server-platform-cli',
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                _last_build_error = ''
                return _cached_auto_bin
            _last_build_error = (proc.stderr or '').strip()[-400:]
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-server-platform-cli` executable or fail closed."""
    global _initial_path_bin
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-server-platform-cli binary is not executable: {_explicit_bin!r}'
        )
    on_path = shutil.which('tofu-server-platform-cli')
    if _initial_path_bin is None:
        _initial_path_bin = on_path or ''
    sources_mtime = _rust_sources_mtime()
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _RUNTIME_DIR / '_bin' / _BIN_NAME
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
    detail = f' (cargo stderr: {_last_build_error})' if _last_build_error else ''
    raise RuntimeError(
        'Rust tofu-server-platform-cli binary not found on PATH or in '
        f'packages/tofu-server-platform/target{detail}'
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
        except (OSError, subprocess.SubprocessError):
            try:
                proc.kill()
            except OSError:
                pass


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
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
    ):
        return _daemon_proc
    binary = resolve_cli_bin()
    try:
        bin_mtime = Path(binary).stat().st_mtime
    except OSError:
        bin_mtime = 0.0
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
    message = str(resp.get('error') or f'Rust server-platform op {op} failed')
    if error_type == 'TypeError':
        raise TypeError(message)
    if error_type == 'KeyError':
        raise KeyError(message)
    if error_type == 'RuntimeError':
        raise RuntimeError(message)
    if error_type == 'PermissionError':
        raise PermissionError(message)
    if error_type == 'FileNotFoundError':
        raise FileNotFoundError(message)
    if error_type == 'OSError':
        raise OSError(message)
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
                    f'tofu-server-platform-cli exited while executing op={op}'
                )
        # Decode OUTSIDE _lock so GC during `json.loads` never deadlocks `_lock`.
        resp = _JSON_LOADS(raw)
        if not resp.get('ok'):
            _raise_rpc_error(resp, op)
        return resp.get('result')
    raise RuntimeError(f'tofu-server-platform-cli failed for op={op}')


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = False,
) -> Any:
    """Execute one pure-Rust `tofu-server-platform-cli jsonl` operation."""
    return _dispatch(op, payload, sanitize=sanitize, strict=strict)


bridge = sys.modules[__name__]
