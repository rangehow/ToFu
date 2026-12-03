"""Persistent JSON-lines bridge to the pure-Rust `tofu-browser-cli` engine."""

from __future__ import annotations

import atexit
from collections import deque
from collections.abc import Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover
    fcntl = None  # type: ignore[assignment]
import hashlib
import importlib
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
_JSON_DUMPS, _JSON_LOADS = json.dumps, json.loads
_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-browser'
_BIN_NAME = 'tofu-browser-cli.exe' if sys.platform == 'win32' else 'tofu-browser-cli'

_lock = threading.Lock()
_explicit_bin, _initial_path_bin, _cached_auto_bin = '', shutil.which('tofu-browser-cli') or '', ''
_daemon_bin, _daemon_pid, _daemon_gen = '', 0, 0
_daemon_proc: subprocess.Popen[str] | None = None
_req_id_counter = itertools.count(1)
_pending_drops: deque[tuple[str, dict[str, Any]]] = deque()


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock, _daemon_proc, _daemon_bin, _daemon_pid = threading.Lock(), None, '', 0
    _pending_drops.clear()


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)

daemon_generation = lambda: _daemon_gen
queue_drop = lambda op, payload: _pending_drops.append((op, payload))
_is_exec = lambda path: path.is_file() and os.access(path, os.X_OK)


def _rust_sources_mtime() -> float:
    latest = max((c.stat().st_mtime for c in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock') if c.is_file()), default=0.0)
    src = _RUST_DIR / 'src'
    return max((p.stat().st_mtime for p in src.rglob('*.rs')), default=latest) if src.is_dir() else latest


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
        cand = cache_dir / profile / _BIN_NAME
        if _is_fresh(cand, sources_mtime):
            return str(cand)
    return ''


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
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
    lock_path, debug_bin = cache_dir / '.tofu-browser-cli-build.lock', cache_dir / 'debug' / _BIN_NAME
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
            if fresh:
                _cached_auto_bin = fresh
                return _cached_auto_bin
            proc = subprocess.run(
                [cargo, 'build', '--locked', '--offline', '--target-dir', str(cache_dir), '--bin', 'tofu-browser-cli'],
                cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_bin):
                _cached_auto_bin = str(debug_bin)
                return _cached_auto_bin
            logger.warning('[BrowserRustBridge] cargo build failed (rc=%s): %s', proc.returncode, (proc.stderr or '')[-400:])
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-browser-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime, on_path, bundled = _rust_sources_mtime(), shutil.which('tofu-browser-cli'), _PKG_DIR / '_bin' / _BIN_NAME
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    for cand in (bundled, _RUST_DIR / 'target' / 'release' / _BIN_NAME, _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
                 _REPO_ROOT / 'target' / 'release' / _BIN_NAME, _REPO_ROOT / 'target' / 'debug' / _BIN_NAME):
        if _is_fresh(cand, sources_mtime):
            return str(cand)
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
    raise RuntimeError('Rust tofu-browser-cli binary not found on PATH or in packages/tofu-browser/target')


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc, _daemon_proc, _daemon_bin, _daemon_pid = _daemon_proc, None, '', 0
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


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen[str]:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    pid, binary = os.getpid(), resolve_cli_bin()
    if _daemon_proc is not None and _daemon_pid == pid and _daemon_proc.poll() is None and _daemon_bin == binary:
        return _daemon_proc
    if _daemon_proc is not None and _daemon_pid != pid:
        _daemon_proc, _daemon_bin, _daemon_pid = None, '', 0
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, 'jsonl'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding='utf-8', bufsize=1,
    )
    _daemon_bin, _daemon_pid = binary, pid
    _daemon_gen += 1
    return _daemon_proc


def sanitize_json(value: Any, _seen: set[int] | None = None, *, nonjson_as_null: bool = False) -> Any:
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else {'__nonfinite__': True}
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, (list, tuple, set, frozenset, Mapping)):
        obj_id, seen = id(value), (set() if _seen is None else _seen)
        if obj_id in seen:
            return None if nonjson_as_null else {'__cycle__': True}
        seen.add(obj_id)
        try:
            if isinstance(value, Mapping):
                return {(k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)):
                        sanitize_json(v, seen, nonjson_as_null=nonjson_as_null) for k, v in value.items()}
            return [sanitize_json(item, seen, nonjson_as_null=nonjson_as_null) for item in value]
        finally:
            seen.discard(obj_id)
    return None if nonjson_as_null else {'__nonjson__': type(value).__name__}


_SIMPLE_ERRORS = {
    'BrowserProtocolRejected': ('lib.browser.protocol', 'BrowserProtocolRejected'),
    'BrowserAccessDenied': ('lib.browser.access', 'BrowserAccessDenied'),
    'AdapterValidationError': ('lib.browser.adapter_errors', 'AdapterValidationError'),
    'SiteReadThrottled': ('lib.browser.site_pacing', 'SiteReadThrottled'),
    'BrowserCommandError': ('lib.browser.page', 'BrowserCommandError'),
}
_BUILTIN_ERRORS = {'TypeError': TypeError, 'KeyError': KeyError, 'RuntimeError': RuntimeError}


def raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    et = resp.get('error_type') or 'ValueError'
    msg = str(resp.get('error') or f'Rust browser op {op} failed')
    if et in _SIMPLE_ERRORS:
        mod, cls = _SIMPLE_ERRORS[et]
        raise getattr(importlib.import_module(mod), cls)(msg)
    if et in _BUILTIN_ERRORS:
        raise _BUILTIN_ERRORS[et](msg)
    if et == 'BadRequest':
        raise importlib.import_module('lib.error_envelope').BadRequest(msg, field=str(resp.get('field') or ''))
    if et == 'BrowserUpgradeRequired':
        raise importlib.import_module('lib.browser.protocol').BrowserUpgradeRequired(
            resp.get('missing') or (), client_id=str(resp.get('client_id') or ''), protocol_version=int(resp.get('protocol_version') or 0))
    if et == 'BrowserWriteAuthorizationRequired':
        raise importlib.import_module('lib.browser.access').BrowserWriteAuthorizationRequired(
            str(resp.get('domain') or ''), client_id=str(resp.get('client_id') or ''), profile=str(resp.get('profile') or ''))
    if et == 'BrowserFileTransferError':
        raise importlib.import_module('lib.browser.file_transfer').BrowserFileTransferError(
            str(resp.get('code') or 'transfer_failed'), msg, status=int(resp.get('status') or 400))
    if et == 'BrowserDownloadTargetError':
        raise importlib.import_module('lib.browser.download_target').BrowserDownloadTargetError(
            code=str(resp.get('code') or 'download_target_error'), message=msg,
            retryable=bool(resp.get('retryable')), next_action=str(resp.get('next_action') or ''))
    if et == 'AdapterExecutionError':
        raise importlib.import_module('lib.browser.adapter_errors').AdapterExecutionError(
            str(resp.get('code') or 'adapter_error'), msg, retryable=bool(resp.get('retryable')), details=resp.get('details'))
    raise ValueError(msg)


def _encode_frame(op: str, body: Any, *, nonjson_as_null: bool, strict: bool) -> str:
    frame = {'id': next(_req_id_counter), 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
        return line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return _JSON_DUMPS(sanitize_json(frame, nonjson_as_null=nonjson_as_null), ensure_ascii=False, allow_nan=False)


def _drain_pending_drop_lines() -> list[str]:
    lines: list[str] = []
    while True:
        try:
            drop_op, drop_payload = _pending_drops.popleft()
        except IndexError:
            return lines
        lines.append(_encode_frame(drop_op, drop_payload, nonjson_as_null=True, strict=False))


def call(op: str, payload: dict[str, Any] | None = None, *, sanitize: bool = False,
         nonjson_as_null: bool = False, strict: bool = False) -> Any:
    body: Any = sanitize_json(payload, nonjson_as_null=nonjson_as_null) if (sanitize and payload is not None) else (payload or {})
    line, drop_lines, raw = _encode_frame(op, body, nonjson_as_null=nonjson_as_null, strict=strict), _drain_pending_drop_lines(), ''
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
