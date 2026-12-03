"""Persistent JSON-lines bridge to the pure-Rust `tofu-turn-lifecycle-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)`.
  2. `tofu-turn-lifecycle-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/conversations/_bin/tofu-turn-lifecycle-cli`).
  4. Package build outputs (`packages/tofu-turn-lifecycle/target/{release,debug}/tofu-turn-lifecycle-cli`).
  5. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-turn-lifecycle-cli`
     into a cached temp target directory when `cargo` and `packages/tofu-turn-lifecycle/Cargo.toml` exist.
"""

from __future__ import annotations

import atexit
import hashlib
import itertools
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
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
from lib.log import get_logger

logger = get_logger(__name__)

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-turn-lifecycle'
_BIN_NAME = (
    'tofu-turn-lifecycle-cli.exe' if sys.platform == 'win32' else 'tofu-turn-lifecycle-cli'
)

_lock = threading.Lock()
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen | None = None
_req_id_counter = itertools.count(1)


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon restarts."""
    return _daemon_gen


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-turn-lifecycle-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-turn-lifecycle-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-turn-lifecycle-cli-build.lock'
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
                    '--no-default-features',
                    '--target-dir',
                    str(cache_dir),
                    '--bin',
                    'tofu-turn-lifecycle-cli',
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-turn-lifecycle-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-turn-lifecycle-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-turn-lifecycle-cli')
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
        'Rust tofu-turn-lifecycle-cli binary not found on PATH or in '
        'packages/tofu-turn-lifecycle/target'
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
        _daemon_proc = None
        _daemon_bin = ''
    binary = resolve_cli_bin()
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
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


def _sanitize_utf8(value: Any) -> Any:
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, list):
        return [_sanitize_utf8(item) for item in value]
    if isinstance(value, tuple):
        return [_sanitize_utf8(item) for item in value]
    if isinstance(value, dict):
        return {
            (_sanitize_utf8(k) if isinstance(k, str) else k): _sanitize_utf8(v)
            for k, v in value.items()
        }
    return value


def _raise_rpc_error(op: str, resp: dict[str, Any]) -> None:
    kind = resp.get('error_kind') or ''
    msg = resp.get('error') or f'Rust turn-lifecycle op {op} failed'
    if kind == 'bad_request':
        raise BadRequest(msg, field=resp.get('field'))
    if kind == 'value_error':
        raise ValueError(msg)
    if kind == 'type_error':
        raise TypeError(msg)
    if kind == 'permission_error':
        raise PermissionError(msg)
    if kind == 'task_board_changed':
        from lib.conversations.coordinator_board_rebase import TaskBoardChanged
        raise TaskBoardChanged()
    if kind == 'attachment_secret':
        from lib.conversations.attachment_secrets import AttachmentSecretRefused
        raise AttachmentSecretRefused(msg)
    if kind == 'attachment_refused':
        from lib.conversations.lead_attachments import AttachmentRefused
        raise AttachmentRefused(msg)
    if kind == 'project_message_error':
        from lib.conversations.project_messages import ProjectMessageError
        raise ProjectMessageError(msg)
    if kind == 'folder_conflict':
        from lib.conversations.folders import FolderRevisionConflict
        raise FolderRevisionConflict(msg)
    if kind == 'storage_integrity':
        from lib.storage.errors import StorageError
        raise StorageError('database_integrity', msg)
    if kind == 'storage_protocol':
        from lib.storage.errors import StorageError
        raise StorageError('database_protocol_error', msg)
    if kind == 'storage_conflict':
        from lib.storage.errors import StorageError
        raise StorageError(resp.get('field') or 'database_conflict', msg)
    if kind == 'lifecycle_conflict':
        from lib.turn_lifecycle import LifecycleConflict
        raise LifecycleConflict(resp.get('field') or 'database_conflict', msg)
    if kind == 'lifecycle_not_found':
        from lib.turn_lifecycle import LifecycleNotFound
        raise LifecycleNotFound(msg)
    if kind == 'json_store_read_error':
        from lib.json_store import JsonStoreReadError
        raise JsonStoreReadError(msg)
    raise RuntimeError(msg)


def call(op: str, payload: dict[str, Any], *, retry: bool = True) -> Any:
    """Execute one Rust `tofu-turn-lifecycle-cli jsonl` operation and return its result."""
    req_id = next(_req_id_counter)
    frame = {'id': req_id, 'op': op, 'payload': payload}
    line = json.dumps(frame, ensure_ascii=False, allow_nan=False)
    try:
        line.encode('utf-8')
    except UnicodeEncodeError:
        line = json.dumps(_sanitize_utf8(frame), ensure_ascii=False, allow_nan=False)
    wire = line + '\n'
    attempts = 2 if retry else 1
    raw = ''
    for attempt in range(attempts):
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(wire)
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
                raise RuntimeError(
                    f'tofu-turn-lifecycle-cli exited while executing op={op}'
                )
        break
    if not raw:
        raise RuntimeError(f'tofu-turn-lifecycle-cli failed for op={op}')
    resp = json.loads(raw)
    if not resp.get('ok'):
        _raise_rpc_error(op, resp)
    return resp.get('result')


def invoke(op: str, action: str, /, **params: Any) -> Any:
    """Shorthand for `call(op, {'action': action, **params})`."""
    params['action'] = action
    return call(op, params)


bridge = sys.modules[__name__]
