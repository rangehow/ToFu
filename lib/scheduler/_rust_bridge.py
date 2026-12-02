"""Fork-safe, GC-safe persistent JSON-lines bridge to pure-Rust `tofu-scheduler-cli`.

Fails closed with `RuntimeError` if no Rust binary is available (zero fallbacks,
zero new env knobs, zero `__del__` bridge calls). `_lock` is held strictly around
pipe I/O and daemon lifecycle — never across JSON serialization/deserialization.
"""

from __future__ import annotations

import atexit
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

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-scheduler'
_BIN_NAME = 'tofu-scheduler-cli.exe' if sys.platform == 'win32' else 'tofu-scheduler-cli'

_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen

_lock = threading.Lock()
_req_ids = itertools.count(1)
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None

_ERROR_MAP: dict[str, type[Exception]] = {
    'TypeError': TypeError,
    'KeyError': KeyError,
    'RuntimeError': RuntimeError,
    'PermissionError': PermissionError,
    'AttributeError': AttributeError,
}


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    with _lock:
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
    """Override the `tofu-scheduler-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-scheduler-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-scheduler-cli-build.lock'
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
                [cargo, 'build', '--locked', '--offline', '--no-default-features',
                 '--target-dir', str(cache_dir), '--bin', 'tofu-scheduler-cli'],
                cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-scheduler-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-scheduler-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-scheduler-cli')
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
    built = _auto_build_cli()
    if built:
        return built
    if shutil.which('cargo') is None:
        if on_path and _is_exec(Path(on_path)):
            return on_path
        if _is_exec(bundled):
            return str(bundled)
    raise RuntimeError(
        'Rust tofu-scheduler-cli binary not found on PATH or in packages/tofu-scheduler/target'
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc, pid = _daemon_proc, _daemon_pid
    _daemon_proc, _daemon_bin, _daemon_pid = None, '', 0
    if proc is not None and pid == os.getpid():
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except OSError:
                pass


def _reset_after_fork() -> None:
    """Discard inherited parent lock and pipe references in forked children."""
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc, _daemon_bin, _daemon_pid = None, '', 0


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked(binary: str) -> subprocess.Popen[str]:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid = os.getpid()
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
    ):
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = _SUBPROCESS_POPEN(
        [binary, 'jsonl'],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        text=True, encoding='utf-8', bufsize=1,
    )
    _daemon_bin, _daemon_pid = binary, pid
    _daemon_gen += 1
    return _daemon_proc


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust op {op} failed')
    if error_type == 'SchedulerRefused':
        from lib.scheduler.authority import SchedulerRefused
        raise SchedulerRefused(str(resp.get('code') or 'scheduler_refused'), message)
    if error_type == 'JSONDecodeError':
        raise json.JSONDecodeError(message, '', 0)
    raise _ERROR_MAP.get(error_type, ValueError)(message)


def _exchange_pipe(binary: str, wire_line: str, op: str) -> str:
    for attempt in range(2):
        with _lock:
            proc = _ensure_daemon_locked(binary)
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(wire_line)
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
                raise RuntimeError(f'tofu-scheduler-cli exited while executing op={op}')
            return raw
    raise RuntimeError(f'tofu-scheduler-cli failed for op={op}')


def call(op: str, payload: dict[str, Any] | None = None) -> Any:
    """Execute one pure-Rust `tofu-scheduler-cli jsonl` operation."""
    binary = resolve_cli_bin()
    line = _JSON_DUMPS({'id': next(_req_ids), 'op': op, 'payload': payload or {}}, ensure_ascii=False)
    line.encode('utf-8')
    raw = _exchange_pipe(binary, line + '\n', op)
    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


def json_safe_raw(val: Any) -> Any:
    """Coerce non-JSON Python scalars (NaN/Inf/custom objects) for Rust numeric parsers."""
    if val is None or isinstance(val, (bool, int, str)):
        return val
    if isinstance(val, float):
        return val if math.isfinite(val) else repr(val)
    return repr(val)


def json_safe_dict(mapping: Any) -> dict[str, Any]:
    """Keep only JSON-serializable finite entries from a string-keyed mapping."""
    if not isinstance(mapping, dict):
        return {}
    out: dict[str, Any] = {}
    for k, v in mapping.items():
        if isinstance(k, str):
            try:
                _JSON_DUMPS(v, allow_nan=False)
                out[k] = v
            except (TypeError, ValueError):
                continue
    return out


bridge = sys.modules[__name__]
