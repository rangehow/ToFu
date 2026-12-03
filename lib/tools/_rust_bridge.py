"""Persistent JSON-lines bridge to the pure-Rust `tofu-tools-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-tools-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/tools/_bin/tofu-tools-cli`).
  4. Package build outputs (`packages/tofu-tools/target/{release,debug}/tofu-tools-cli`).
  5. Initial `PATH` lookup captured at import time.
  6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-tools-cli`
     when `cargo` and `packages/tofu-tools/Cargo.toml` are present.

Fails closed with `RuntimeError` if no Rust binary is available — there is no
duplicate Python fallback implementation.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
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

from lib.log import get_logger

logger = get_logger(__name__)

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-tools'
_BIN_NAME = 'tofu-tools-cli.exe' if sys.platform == 'win32' else 'tofu-tools-cli'

# Capture original Popen reference at import time so tests that patch
# subprocess.Popen do not accidentally intercept the internal pure-Rust daemon.
_SUBPROCESS_POPEN = subprocess.Popen

_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-tools-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_mtime: float = 0.0
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen | None = None
_req_counter = itertools.count(1)


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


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


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    for profile in ('release', 'debug'):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    return ''


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-tools-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-tools-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-tools-cli-build.lock'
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
                    'tofu-tools-cli',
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
                '[ToolsRustBridge] cargo build failed (rc=%s): %s',
                proc.returncode,
                (proc.stderr or '')[-400:],
            )
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-tools-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-tools-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-tools-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _PKG_DIR / '_bin' / _BIN_NAME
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
        'Rust tofu-tools-cli binary not found on PATH or in '
        'packages/tofu-tools/target'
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
            logger.debug('[ToolsRustBridge] graceful daemon shutdown failed: %s', exc)
            try:
                proc.kill()
            except OSError as kill_exc:
                logger.debug('[ToolsRustBridge] daemon kill failed: %s', kill_exc)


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
    if value is None or isinstance(value, (bool, int)):
        return value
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
                (k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)):
                sanitize_json(v, seen)
                for k, v in value.items()
            }
        finally:
            seen.discard(obj_id)
    return None


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust tools op {op} failed')
    if error_type == 'ToolContractError':
        from lib.tools.contracts import ToolContractError
        raise ToolContractError(
            str(resp.get('code') or 'invalid_tool_contract'),
            message,
            path=str(resp.get('path') or '$'),
            retryable=bool(resp.get('retryable', True)),
            next_action=str(resp.get('next_action') or 'Match arguments_schema and retry.'),
        )
    if error_type == 'ProgramExecutionError':
        from lib.tools.program_contract import ProgramExecutionError
        detail = resp.get('detail')
        kwargs = detail if isinstance(detail, dict) else {}
        raise ProgramExecutionError(
            str(resp.get('code') or 'program_error'),
            message,
            **kwargs,
        )
    if error_type == 'CustomToolError':
        from lib.tools.tool_env import CustomToolError
        raise CustomToolError(message)
    if error_type == 'TypeError':
        raise TypeError(message)
    if error_type == 'KeyError':
        raise KeyError(message)
    if error_type == 'RuntimeError':
        raise RuntimeError(message)
    raise ValueError(message)


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = False,
) -> Any:
    """Execute one pure-Rust `tofu-tools-cli jsonl` operation.

    GC-safe locking discipline: `_lock` is held strictly around pipe I/O and
    daemon lifecycle only — never across `sanitize_json`, `json.dumps`,
    `json.loads`, or exception construction.
    """
    body = sanitize_json(payload) if sanitize and payload is not None else (payload or {})
    req_id = next(_req_counter)
    frame = {'id': req_id, 'op': op, 'payload': body}
    try:
        line = json.dumps(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        line = json.dumps(sanitize_json(frame), ensure_ascii=False, allow_nan=False)
    payload_line = line + '\n'
    raw = ''
    for attempt in range(2):
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(payload_line)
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
                raise RuntimeError(f'tofu-tools-cli exited while executing op={op}')
            break
    if not raw:
        raise RuntimeError(f'tofu-tools-cli failed for op={op}')
    resp = json.loads(raw)
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
