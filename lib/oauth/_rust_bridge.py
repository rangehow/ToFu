"""Persistent JSON-lines bridge to the pure-Rust `tofu-oauth-cli` engine.

Fails closed with `RuntimeError` if no fresh Rust binary is available.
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

from lib.log import get_logger

logger = get_logger(__name__)

_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-oauth'
_BIN_NAME = 'tofu-oauth-cli.exe' if sys.platform == 'win32' else 'tofu-oauth-cli'

_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-oauth-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen | None = None
_req_ids = itertools.count(1)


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
    """Override the `tofu-oauth-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-oauth-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-oauth-cli-build.lock'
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
                [cargo, 'build', '--locked', '--offline',
                 '--target-dir', str(cache_dir), '--bin', 'tofu-oauth-cli'],
                cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            logger.warning('[OAuthRustBridge] cargo build failed (rc=%s): %s',
                           proc.returncode, (proc.stderr or '')[-400:])
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-oauth-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-oauth-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-oauth-cli')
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
        'Rust tofu-oauth-cli binary not found on PATH or in packages/tofu-oauth/target'
    )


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


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid, _req_ids
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0
    _req_ids = itertools.count(1)


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid = os.getpid()
    if _daemon_proc is not None and _daemon_pid == pid and _daemon_proc.poll() is None:
        return _daemon_proc
    binary = resolve_cli_bin()
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc, _daemon_bin, _daemon_pid = None, '', 0
    _close_daemon_locked()
    _daemon_proc = _SUBPROCESS_POPEN(
        [binary, 'jsonl'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, encoding='utf-8', bufsize=1,
    )
    _daemon_bin, _daemon_pid = binary, pid
    _daemon_gen += 1
    return _daemon_proc


def sanitize_json(value: Any) -> Any:
    """Convert non-JSON Python scalars (NaN/Inf, sets, tuples, arbitrary objects) cleanly."""
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, (list, tuple, set, frozenset)):
        return [sanitize_json(item) for item in value]
    if isinstance(value, dict):
        return {
            (k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)):
            sanitize_json(v)
            for k, v in value.items()
        }
    return None


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust oauth op {op} failed')
    if error_type == 'ModelRoutingError':
        from lib.model_routing.domain import ModelRoutingError
        kwargs = {k: str(resp[k]) for k in ('kind', 'field') if resp.get(k)}
        raise ModelRoutingError(message, **kwargs)
    if error_type == 'OAuthExchangeError':
        from lib.oauth.token_store import OAuthExchangeError
        raise OAuthExchangeError(
            message, status_code=int(resp.get('status_code') or 0),
            detail=str(resp.get('detail') or ''), reason=str(resp.get('reason') or ''),
        )
    if error_type == 'SubscriptionCredentialUnavailableError':
        from lib.llm.llm_errors import SubscriptionCredentialUnavailableError
        raise SubscriptionCredentialUnavailableError(
            reason=str(resp.get('reason') or message),
            credential_source=str(resp.get('credential_source') or 'tofu_oauth'),
            transient=bool(resp.get('transient', False)),
        )
    if error_type == 'InstallFailure':
        from lib.oauth.subscription_cli_install import InstallFailure
        raise InstallFailure(message)
    if error_type == 'JsonStoreReadError':
        from lib.json_store import JsonStoreReadError
        raise JsonStoreReadError(message)
    if error_type == 'AntigravityError':
        from lib.oauth.antigravity import AntigravityError
        raise AntigravityError(message)
    if error_type == 'NativeRouteError':
        from lib.model_routing.native_route import NativeRouteError
        raise NativeRouteError(message)
    exc_cls = {'TypeError': TypeError, 'KeyError': KeyError, 'RuntimeError': RuntimeError}.get(
        error_type, ValueError)
    raise exc_cls(message)


def call(op: str, payload: dict[str, Any] | None = None, *, sanitize: bool = False) -> Any:
    """Execute one pure-Rust `tofu-oauth-cli jsonl` operation."""
    body = sanitize_json(payload) if sanitize and payload is not None else (payload or {})
    frame = {'id': next(_req_ids), 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
    except (TypeError, ValueError, UnicodeEncodeError):
        line = _JSON_DUMPS(sanitize_json(frame), ensure_ascii=False, allow_nan=False)
    wire = line + '\n'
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
            if raw:
                break
            _close_daemon_locked()
            if attempt == 1:
                raise RuntimeError(f'tofu-oauth-cli exited while executing op={op}')
    if not raw:
        raise RuntimeError(f'tofu-oauth-cli failed for op={op}')
    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
