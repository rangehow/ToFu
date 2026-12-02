"""Fork-safe & GC-safe persistent JSONL bridge to pure-Rust `tofu-business-domains-cli`."""

from __future__ import annotations

import atexit
from collections.abc import Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover
    fcntl = None
import hashlib
import importlib
import itertools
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

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-business-domains'
_BIN_NAME = 'tofu-business-domains-cli.exe' if sys.platform == 'win32' else 'tofu-business-domains-cli'

_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen
_SUBPROCESS_RUN = subprocess.run

_REQ_COUNTER = itertools.count(1)
_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-business-domains-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None

_SIMPLE_ERRORS: dict[str, tuple[str, str]] = {
    'GoalNotFound': ('lib.myday.goals', 'GoalNotFound'),
    'AutomationConflict': ('lib.automations.errors', 'AutomationConflict'),
    'PortableChatError': ('lib.conv_ref.portable', 'PortableChatError'),
    'TranscriptExportError': ('lib.conv_ref._export', 'TranscriptExportError'),
    'PricingError': ('lib.billing.pricing', 'PricingError'),
    'BillingError': ('lib.billing.wallet', 'BillingError'),
    'IncompleteRequestUsage': ('lib.billing.request_settlement', 'IncompleteRequestUsage'),
    'RedeemCodeNotFound': ('lib.billing.redeem_codes', 'RedeemCodeNotFound'),
    'RedeemCodeExpired': ('lib.billing.redeem_codes', 'RedeemCodeExpired'),
    'RedeemCodeAlreadyUsed': ('lib.billing.redeem_codes', 'RedeemCodeAlreadyUsed'),
    'RecoveryRefused': ('lib.orchestration.execution_journal', 'RecoveryRefused'),
    'GoalRunLifecycleError': ('lib.goal_runs.service', 'GoalRunLifecycleError'),
    'AgentConfigurationError': ('tofu_agent.models', 'AgentConfigurationError'),
    'AgentRuntimeError': ('tofu_agent.models', 'AgentRuntimeError'),
    'ModelRoutingStoreError': ('tofu_agent.provider_store', 'ModelRoutingStoreError'),
    'ModelRoutingConfigurationLocked': ('tofu_agent.provider_setup', 'ModelRoutingConfigurationLocked'),
    'LayoutInputError': ('lib.pdf_relayout', 'LayoutInputError'),
    'RenderInputError': ('lib.pdf_parser.render', 'RenderInputError'),
    'RenderInvariantError': ('lib.pdf_parser.render', 'RenderInvariantError'),
    'ScannedPageUnsupported': ('lib.pdf_parser.page_source', 'ScannedPageUnsupported'),
    'PageTranslationRefused': ('lib.pdf_parser.page_source', 'PageTranslationRefused'),
}
_BUILTIN_ERRORS: dict[str, type[Exception]] = {
    'TypeError': TypeError, 'KeyError': KeyError, 'LookupError': LookupError,
    'PermissionError': PermissionError, 'RuntimeError': RuntimeError,
}


def daemon_generation() -> int:
    return _daemon_gen


def daemon_pid() -> int:
    with _lock:
        return int(_daemon_proc.pid or 0) if (_daemon_proc is not None and _daemon_proc.poll() is None) else 0


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _rust_sources_mtime() -> float:
    latest = 0.0
    for cand in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock'):
        if cand.is_file():
            latest = max(latest, cand.stat().st_mtime)
    src_dir = _RUST_DIR / 'src'
    if src_dir.is_dir():
        for pattern in ('*.rs', '*.json'):
            for path in src_dir.rglob(pattern):
                latest = max(latest, path.stat().st_mtime)
    return latest


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


def reset_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-business-domains-cli-cache-{repo_hash}'
    candidate = cache_dir / 'debug' / _BIN_NAME
    if _is_fresh(candidate, sources_mtime):
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_fd = None
    if fcntl is not None:
        lock_fd = os.open(str(cache_dir / '.build.lock'), os.O_CREAT | os.O_RDWR, 0o600)
        fcntl.flock(lock_fd, fcntl.LOCK_EX)
    try:
        if _is_fresh(candidate, sources_mtime):
            _cached_auto_bin = str(candidate)
            return _cached_auto_bin
        proc = subprocess.run(
            [cargo, 'build', '--locked', '--offline', '--target-dir', str(cache_dir), '--bin', 'tofu-business-domains-cli'],
            cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
        )
        if proc.returncode == 0 and _is_exec(candidate):
            _cached_auto_bin = str(candidate)
            return _cached_auto_bin
        logger.warning('[BusinessDomainsRustBridge] cargo build failed (rc=%s): %s', proc.returncode, (proc.stderr or '')[-400:])
        return ''
    finally:
        if lock_fd is not None:
            try:
                fcntl.flock(lock_fd, fcntl.LOCK_UN)
            finally:
                os.close(lock_fd)


def resolve_cli_bin() -> str:
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-business-domains-cli binary is not executable: {_explicit_bin!r}')
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-business-domains-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    for cand in (
        _PKG_DIR / '_bin' / _BIN_NAME,
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'release' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_fresh(cand, sources_mtime):
            return str(cand)
    if _initial_path_bin and _is_fresh(Path(_initial_path_bin), sources_mtime):
        return _initial_path_bin
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError('Rust tofu-business-domains-cli binary not found on PATH or in packages/tofu-business-domains/target')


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


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock, _daemon_proc, _daemon_bin, _daemon_pid = threading.Lock(), None, '', 0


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


def sanitize_json(value: Any, _seen: set[int] | None = None) -> Any:
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, os.PathLike):
        return os.fspath(value)
    if isinstance(value, (list, tuple, set, frozenset, Mapping)):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None
        seen.add(obj_id)
        try:
            if isinstance(value, Mapping):
                return {
                    (k.encode('utf-8', 'replace').decode('utf-8') if isinstance(k, str) else str(k)): sanitize_json(v, seen)
                    for k, v in value.items()
                }
            return [sanitize_json(item, seen) for item in value]
        finally:
            seen.discard(obj_id)
    return None


def _encode_request(op: str, payload: dict[str, Any] | None, *, sanitize: bool, strict: bool) -> tuple[int, str]:
    body = sanitize_json(payload) if (sanitize and payload is not None) else (payload or {})
    req_id = next(_REQ_COUNTER)
    frame = {'id': req_id, 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
        return req_id, line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return req_id, _JSON_DUMPS(sanitize_json(frame), ensure_ascii=False, allow_nan=False)


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust op {op} failed')
    if error_type == 'StorageError':
        from lib.storage.errors import StorageError
        raise StorageError(str(resp.get('code') or 'database_protocol_error'), message)
    if error_type == 'BadRequest':
        from lib.error_envelope import BadRequest
        field = resp.get('field')
        raise BadRequest(message, field=str(field)) if field else BadRequest(message)
    if error_type == 'AutomationError':
        from lib.automations.errors import AutomationError
        raise AutomationError(str(resp.get('code') or 'invalid_automation'), message, path=str(resp.get('path') or ''))
    if error_type == 'InsufficientFunds':
        from lib.billing.wallet import InsufficientFunds
        extra = resp.get('extra') or {}
        raise InsufficientFunds(
            str(extra.get('user_id') or ''),
            balance_micro=int(extra.get('balance_micro') or 0),
            needed_micro=int(extra.get('needed_micro') or 0),
        )
    spec = _SIMPLE_ERRORS.get(error_type)
    if spec is not None:
        raise getattr(importlib.import_module(spec[0]), spec[1])(message)
    builtin_cls = _BUILTIN_ERRORS.get(error_type)
    raise (builtin_cls or ValueError)(message)


def call(op: str, payload: dict[str, Any] | None = None, *, sanitize: bool = False, strict: bool = True) -> Any:
    """Execute one pure-Rust `tofu-business-domains-cli jsonl` op (I/O-only `_lock`)."""
    req_id, line = _encode_request(op, payload, sanitize=sanitize, strict=strict)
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
            except BaseException:
                _close_daemon_locked()
                raise
            if not raw:
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise RuntimeError(f'tofu-business-domains-cli exited while executing op={op}')
            break
    if not raw:
        raise RuntimeError(f'tofu-business-domains-cli failed for op={op}')
    resp = _JSON_LOADS(raw)
    if resp.get('id') != req_id:
        with _lock:
            _close_daemon_locked()
        raise RuntimeError(f'tofu-business-domains-cli protocol desync for op={op} (expected id={req_id}, got {resp.get("id")!r})')
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
