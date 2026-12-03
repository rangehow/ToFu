"""Fork-safe & GC-safe persistent JSON-lines bridge to pure-Rust `tofu-memory-cli`.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)`.
  2. `tofu-memory-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/memory/_bin/tofu-memory-cli`).
  4. Package build outputs (`packages/tofu-memory/target/{release,debug}/tofu-memory-cli`).
  5. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-memory-cli`
     into a repo-hashed cached temp target directory when `cargo` and Cargo.toml exist.
"""

from __future__ import annotations

import atexit
from collections import deque
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
import itertools
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any

from lib.error_envelope import BadRequest

# Bind stdlib codecs and subprocess.Popen at import time; keep subprocess.run
# un-aliased in `_auto_build_cli` so freshness tests can monkeypatch `mod.subprocess.run`.
_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-memory'
_BIN_NAME = 'tofu-memory-cli.exe' if sys.platform == 'win32' else 'tofu-memory-cli'

_lock = threading.Lock()
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None
_req_id_counter = itertools.count(1)
_pending_drops: deque[tuple[str, dict[str, Any], int | None]] = deque()


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon restarts."""
    return _daemon_gen


def queue_drop(op: str, payload: dict[str, Any], generation: int | None = None) -> None:
    """Queue a stateful handle drop for the next RPC call (GC-safe, lock-free)."""
    _pending_drops.append((op, payload, generation))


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


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    for profile in ('release', 'debug'):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    return ''


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-memory-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-memory-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-memory-cli-build.lock'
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
                 '--target-dir', str(cache_dir), '--bin', 'tofu-memory-cli'],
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
    """Resolve the pure-Rust `tofu-memory-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-memory-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-memory-cli')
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
    raise RuntimeError('Rust tofu-memory-cli binary not found on PATH or in packages/tofu-memory/target')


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
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0
    _pending_drops.clear()


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen[str]:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid = os.getpid()
    if _daemon_proc is not None and _daemon_pid == pid and _daemon_proc.poll() is None:
        return _daemon_proc
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc = None
        _daemon_bin = ''
    binary = resolve_cli_bin()
    _close_daemon_locked()
    _daemon_proc = _SUBPROCESS_POPEN(
        [binary, 'jsonl'],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        text=True, encoding='utf-8', bufsize=1,
    )
    _daemon_bin = binary
    _daemon_pid = pid
    _daemon_gen += 1
    return _daemon_proc


def _sanitize_utf8(value: Any) -> Any:
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, (list, tuple)):
        return [_sanitize_utf8(item) for item in value]
    if isinstance(value, dict):
        return {(_sanitize_utf8(k) if isinstance(k, str) else k): _sanitize_utf8(v) for k, v in value.items()}
    return value


def _encode_frame(op: str, payload: dict[str, Any]) -> str:
    frame = {'id': next(_req_id_counter), 'op': op, 'payload': payload}
    line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
    try:
        line.encode('utf-8')
        return line
    except UnicodeEncodeError:
        return _JSON_DUMPS(_sanitize_utf8(frame), ensure_ascii=False, allow_nan=False)


def _drain_drop_lines() -> list[tuple[int | None, str]]:
    lines: list[tuple[int | None, str]] = []
    while True:
        try:
            op, payload, gen = _pending_drops.popleft()
        except IndexError:
            break
        lines.append((gen, _encode_frame(op, payload)))
    return lines


def _raise_rpc_error(op: str, resp: dict[str, Any]) -> None:
    kind = resp.get('error_kind') or ''
    msg = resp.get('error') or f'Rust memory op {op} failed'
    if kind == 'bad_request':
        raise BadRequest(msg, field=resp.get('field'))
    if kind == 'value_error':
        raise ValueError(msg)
    if kind == 'type_error':
        raise TypeError(msg)
    if kind == 'permission_error':
        raise PermissionError(msg)
    if kind == 'context_validation':
        from lib.memory.user_profile._context import ContextValidationError
        raise ContextValidationError(msg)
    if kind == 'context_conflict':
        from lib.memory.user_profile._context import ContextConflictError
        raise ContextConflictError(msg)
    if kind == 'revision_conflict':
        from lib.memory.storage._crud import MemoryRevisionConflict
        raise MemoryRevisionConflict(msg)
    if kind == 'fact_conflict':
        from lib.memory.working_facts.repository import FactConflict
        raise FactConflict(msg)
    if kind == 'fact_not_found':
        from lib.memory.working_facts.repository import FactNotFound
        raise FactNotFound(msg)
    if kind == 'fact_unavailable':
        from lib.memory.working_facts.repository import FactsUnavailable
        raise FactsUnavailable(msg)
    if kind == 'fact_input':
        from lib.memory.working_facts.contract import FactInputError
        raise FactInputError(msg)
    raise RuntimeError(msg)


def call(op: str, payload: dict[str, Any], *, retry: bool = True) -> Any:
    """Execute one Rust `tofu-memory-cli jsonl` operation and return its result."""
    line = _encode_frame(op, payload)
    drop_lines = _drain_drop_lines()
    attempts = 2 if retry else 1
    raw = ''
    for attempt in range(attempts):
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                while drop_lines:
                    drop_gen, drop_line = drop_lines.pop(0)
                    if drop_gen is not None and drop_gen != _daemon_gen:
                        continue
                    proc.stdin.write(drop_line + '\n')
                    proc.stdin.flush()
                    if not proc.stdout.readline():
                        raise BrokenPipeError('tofu-memory-cli exited during drop')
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
                raise RuntimeError(f'tofu-memory-cli exited while executing op={op}')
        resp = _JSON_LOADS(raw)
        if not resp.get('ok'):
            _raise_rpc_error(op, resp)
        return resp.get('result')
    raise RuntimeError(f'tofu-memory-cli failed for op={op}')


bridge = sys.modules[__name__]
