"""Persistent JSON-lines bridge to the pure-Rust `tofu-browser-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-browser-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/browser/_bin/tofu-browser-cli`).
  4. Package build outputs (`packages/tofu-browser/target/{release,debug}/tofu-browser-cli`).
  5. Initial `PATH` lookup captured at import time.
  6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-browser-cli`
     when `cargo` and `packages/tofu-browser/Cargo.toml` are present.

Lock & GC discipline:
  - `_lock` is held strictly around subprocess lifecycle and pipe I/O ONLY —
    never across `json.dumps`, `json.loads`, `sanitize_json`, or `__del__`.
  - `__del__` handlers enqueue drops onto a lock-free `deque` via `queue_drop()`.
  - Fails closed with `RuntimeError` if no Rust binary is available — zero
    duplicate pure-Python fallback.
"""

from __future__ import annotations

import atexit
from collections import deque
from collections.abc import Mapping
import itertools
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

_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-browser'
_BIN_NAME = 'tofu-browser-cli.exe' if sys.platform == 'win32' else 'tofu-browser-cli'

_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-browser-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None
_req_id_counter = itertools.count(1)
_pending_drops: deque[tuple[str, dict[str, Any]]] = deque()


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def queue_drop(op: str, payload: dict[str, Any]) -> None:
    """Queue a stateful handle drop to be flushed on the next RPC call (GC-safe, lock-free)."""
    _pending_drops.append((op, payload))


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _rust_sources_mtime() -> float:
    latest = 0.0
    for candidate in (
        _RUST_DIR / 'Cargo.toml',
        _RUST_DIR / 'Cargo.lock',
    ):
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
    """Override the `tofu-browser-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-browser-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-browser-cli-build.lock'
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
                    'tofu-browser-cli',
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
                '[BrowserRustBridge] cargo build failed (rc=%s): %s',
                proc.returncode,
                (proc.stderr or '')[-400:],
            )
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-browser-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-browser-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-browser-cli')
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
        'Rust tofu-browser-cli binary not found on PATH or in '
        'packages/tofu-browser/target'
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
        except (OSError, subprocess.SubprocessError) as exc:
            logger.debug('[BrowserRustBridge] graceful daemon shutdown failed: %s', exc)
            try:
                proc.kill()
            except OSError as kill_exc:
                logger.debug('[BrowserRustBridge] daemon kill failed: %s', kill_exc)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen[str]:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid = os.getpid()
    binary = resolve_cli_bin()
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
    ):
        return _daemon_proc
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc = None
        _daemon_bin = ''
        _daemon_pid = 0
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


def sanitize_json(
    value: Any,
    _seen: set[int] | None = None,
    *,
    nonjson_as_null: bool = False,
) -> Any:
    """Convert Python values cleanly into finite UTF-8 JSON values."""
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else {'__nonfinite__': True}
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, (list, tuple, set, frozenset)):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None if nonjson_as_null else {'__cycle__': True}
        seen.add(obj_id)
        try:
            return [sanitize_json(item, seen, nonjson_as_null=nonjson_as_null) for item in value]
        finally:
            seen.discard(obj_id)
    if isinstance(value, Mapping):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None if nonjson_as_null else {'__cycle__': True}
        seen.add(obj_id)
        try:
            return {
                (k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)):
                sanitize_json(v, seen, nonjson_as_null=nonjson_as_null)
                for k, v in value.items()
            }
        finally:
            seen.discard(obj_id)
    if nonjson_as_null:
        return None
    return {'__nonjson__': type(value).__name__}


def raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    """Reconstruct and raise the typed Python exception returned by `tofu-browser-cli`."""
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust browser op {op} failed')
    if error_type == 'BadRequest':
        from lib.error_envelope import BadRequest
        raise BadRequest(message, field=str(resp.get('field') or ''))
    if error_type == 'BrowserProtocolRejected':
        from lib.browser.protocol import BrowserProtocolRejected
        raise BrowserProtocolRejected(message)
    if error_type == 'BrowserUpgradeRequired':
        from lib.browser.protocol import BrowserUpgradeRequired
        raise BrowserUpgradeRequired(
            resp.get('missing') or (),
            client_id=str(resp.get('client_id') or ''),
            protocol_version=int(resp.get('protocol_version') or 0),
        )
    if error_type == 'BrowserAccessDenied':
        from lib.browser.access import BrowserAccessDenied
        raise BrowserAccessDenied(message)
    if error_type == 'BrowserWriteAuthorizationRequired':
        from lib.browser.access import BrowserWriteAuthorizationRequired
        raise BrowserWriteAuthorizationRequired(
            str(resp.get('domain') or ''),
            client_id=str(resp.get('client_id') or ''),
            profile=str(resp.get('profile') or ''),
        )
    if error_type == 'BrowserFileTransferError':
        from lib.browser.file_transfer import BrowserFileTransferError
        raise BrowserFileTransferError(
            str(resp.get('code') or 'transfer_failed'),
            message,
            status=int(resp.get('status') or 400),
        )
    if error_type == 'BrowserDownloadTargetError':
        from lib.browser.download_target import BrowserDownloadTargetError
        raise BrowserDownloadTargetError(
            code=str(resp.get('code') or 'download_target_error'),
            message=message,
            retryable=bool(resp.get('retryable')),
            next_action=str(resp.get('next_action') or ''),
        )
    if error_type == 'AdapterValidationError':
        from lib.browser.adapter_errors import AdapterValidationError
        raise AdapterValidationError(message)
    if error_type == 'AdapterExecutionError':
        from lib.browser.adapter_errors import AdapterExecutionError
        raise AdapterExecutionError(
            str(resp.get('code') or 'adapter_error'),
            message,
            retryable=bool(resp.get('retryable')),
            details=resp.get('details'),
        )
    if error_type == 'SiteReadThrottled':
        from lib.browser.site_pacing import SiteReadThrottled
        raise SiteReadThrottled(message)
    if error_type == 'TypeError':
        raise TypeError(message)
    if error_type == 'KeyError':
        raise KeyError(message)
    if error_type == 'RuntimeError':
        raise RuntimeError(message)
    raise ValueError(message)


def _encode_frame(
    op: str,
    body: Any,
    *,
    nonjson_as_null: bool,
    strict: bool,
) -> str:
    req_id = next(_req_id_counter)
    frame = {'id': req_id, 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
        return line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return _JSON_DUMPS(
            sanitize_json(frame, nonjson_as_null=nonjson_as_null),
            ensure_ascii=False,
            allow_nan=False,
        )


def _drain_pending_drop_lines() -> list[str]:
    """Drain and pre-serialize queued drops OUTSIDE `_lock`."""
    lines: list[str] = []
    while True:
        try:
            drop_op, drop_payload = _pending_drops.popleft()
        except IndexError:
            break
        lines.append(
            _encode_frame(drop_op, drop_payload, nonjson_as_null=True, strict=False)
        )
    return lines


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    nonjson_as_null: bool = False,
    strict: bool = False,
) -> Any:
    """Execute one pure-Rust `tofu-browser-cli jsonl` operation.

    `_lock` is acquired strictly around pipe I/O only — all JSON encoding and
    decoding happen outside the lock to prevent GC/finalizer reentrancy deadlocks.
    """
    if sanitize and payload is not None:
        body: Any = sanitize_json(payload, nonjson_as_null=nonjson_as_null)
    else:
        body = payload or {}
    line = _encode_frame(op, body, nonjson_as_null=nonjson_as_null, strict=strict)
    drop_lines = _drain_pending_drop_lines()

    raw = ''
    for attempt in range(2):
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                for drop_line in drop_lines:
                    proc.stdin.write(drop_line + '\n')
                    proc.stdin.flush()
                    proc.stdout.readline()
                drop_lines = []
                proc.stdin.write(line + '\n')
                proc.stdin.flush()
                raw = proc.stdout.readline()
            except (BrokenPipeError, OSError):
                _close_daemon_locked()
                drop_lines = []
                if attempt == 0:
                    continue
                raise
            if not raw:
                _close_daemon_locked()
                drop_lines = []
                if attempt == 0:
                    continue
                raise RuntimeError(f'tofu-browser-cli exited while executing op={op}')
        break

    if not raw:
        raise RuntimeError(f'tofu-browser-cli failed for op={op}')

    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
