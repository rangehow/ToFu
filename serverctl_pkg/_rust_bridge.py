"""Fork-safe, GC-safe, & Green-Spine-hardened JSONL bridge to `tofu-runtime-ops-cli`.

Shared across `rootless_vm/`, `serverctl_pkg/`, `lib/desktop/`, and
`lib/desktop_dist/`. Intentionally stdlib-only and Windows-import-safe.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-runtime-ops-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`serverctl_pkg/_bin/tofu-runtime-ops-cli`).
  4. Package build outputs (`packages/tofu-runtime-ops/target/{release,debug}/tofu-runtime-ops-cli`)
     when fresh relative to Rust sources.
  5. Initial `PATH` lookup captured at import time.
  6. Automatic offline `cargo build --locked --offline --target-dir <repo-scoped-cache>
     --bin tofu-runtime-ops-cli` serialized with `fcntl.flock` (POSIX) and checked
     against `_rust_sources_mtime()` freshness.

Lock & GC discipline:
  - `_lock` is held STRICTLY around subprocess lifecycle and pipe
    `stdin.write`/`stdin.flush`/`stdout.readline` ONLY — NEVER across
    `_JSON_DUMPS`, `_JSON_LOADS`, `_encode_request`, or `sanitize_json`.
  - Fork-safe via `os.register_at_fork(after_in_child=_reset_after_fork)`
    (guarded for Windows) and PID checks.
  - Zero `__del__` methods anywhere in this module.
  - Stdlib JSON codecs and subprocess entry points bound at import time.
  - Fails closed with `RuntimeError` when binary is absent/unexecutable —
    zero Python fallback implementations.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
import hashlib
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

try:
    import fcntl as _fcntl
except ImportError:  # pragma: no cover - Windows CPython lacks fcntl
    _fcntl = None  # type: ignore[assignment]

logger = logging.getLogger(__name__)

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-runtime-ops'
_BIN_NAME = (
    'tofu-runtime-ops-cli.exe'
    if sys.platform == 'win32'
    else 'tofu-runtime-ops-cli'
)

# Bind stdlib codecs and process helpers at import time so monkeypatching in
# caller tests cannot interfere with the internal pure-Rust RPC daemon.
_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen
_SUBPROCESS_RUN = subprocess.run
_SHUTIL_WHICH = shutil.which

_REQ_COUNTER = itertools.count(1)
_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = _SHUTIL_WHICH('tofu-runtime-ops-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def daemon_pid() -> int:
    """Return the PID of the currently running persistent JSONL daemon (or 0)."""
    proc = _daemon_proc
    if proc is not None and _daemon_pid == os.getpid() and proc.poll() is None:
        return int(proc.pid)
    return 0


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


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-runtime-ops-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


def reset_daemon() -> None:
    """Terminate any running persistent JSONL daemon cleanly."""
    with _lock:
        _close_daemon_locked()


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin and _is_exec(Path(_cached_auto_bin)):
        if Path(_cached_auto_bin).stat().st_mtime >= sources_mtime:
            return _cached_auto_bin
        _cached_auto_bin = ''
    cargo = shutil.which('cargo') or _SHUTIL_WHICH('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-runtime-ops-cli-cache-{repo_hash}'
    candidate = cache_dir / 'debug' / _BIN_NAME
    if _is_exec(candidate) and candidate.stat().st_mtime >= sources_mtime:
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_file = None
    try:
        if _fcntl is not None:
            lock_file = open(cache_dir / '.build.lock', 'a+', encoding='utf-8')
            _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_EX)
        # Re-check freshness after acquiring cross-process build lock.
        sources_mtime = _rust_sources_mtime()
        if _is_exec(candidate) and candidate.stat().st_mtime >= sources_mtime:
            _cached_auto_bin = str(candidate)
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
                'tofu-runtime-ops-cli',
            ],
            cwd=str(_RUST_DIR),
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0 and _is_exec(candidate):
            _cached_auto_bin = str(candidate)
            return _cached_auto_bin
        logger.warning(
            '[RuntimeOpsRustBridge] cargo build failed (rc=%s): %s',
            proc.returncode,
            (proc.stderr or '')[-400:],
        )
        return ''
    finally:
        if lock_file is not None:
            try:
                if _fcntl is not None:
                    _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_UN)
            except OSError:
                pass
            try:
                lock_file.close()
            except OSError:
                pass


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-runtime-ops-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-runtime-ops-cli binary is not executable: {_explicit_bin!r}'
        )
    on_path = _SHUTIL_WHICH('tofu-runtime-ops-cli')
    if on_path and _is_exec(Path(on_path)):
        return on_path
    bundled = _PKG_DIR / '_bin' / _BIN_NAME
    if _is_exec(bundled):
        return str(bundled)
    sources_mtime = _rust_sources_mtime()
    for candidate in (
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_exec(candidate) and candidate.stat().st_mtime >= sources_mtime:
            return str(candidate)
    if _initial_path_bin and _is_exec(Path(_initial_path_bin)):
        return _initial_path_bin
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError(
        'Rust tofu-runtime-ops-cli binary not found on PATH or in '
        'packages/tofu-runtime-ops/target'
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
        except (OSError, subprocess.SubprocessError):
            try:
                proc.kill()
            except OSError:
                pass


def _reset_after_fork() -> None:
    """Discard inherited parent lock and pipe references in forked children."""
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_reset_after_fork)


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
    _daemon_pid = pid
    _daemon_gen += 1
    return _daemon_proc


def sanitize_json(
    value: Any,
    _seen: set[int] | None = None,
    *,
    nonjson_as_null: bool = True,
) -> Any:
    """Convert non-JSON Python values cleanly into finite UTF-8 JSON values."""
    if value is None or isinstance(value, bool):
        return value
    if isinstance(value, int):
        try:
            if not math.isfinite(float(value)):
                return None if nonjson_as_null else {'__nonfinite__': True}
        except OverflowError:
            return None if nonjson_as_null else {'__nonfinite__': True}
        return value
    if isinstance(value, float):
        return (
            value
            if math.isfinite(value)
            else (None if nonjson_as_null else {'__nonfinite__': True})
        )
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, os.PathLike):
        return os.fspath(value)
    if isinstance(value, (list, tuple, set, frozenset)):
        obj_id = id(value)
        seen = set() if _seen is None else _seen
        if obj_id in seen:
            return None if nonjson_as_null else {'__cycle__': True}
        seen.add(obj_id)
        try:
            return [
                sanitize_json(item, seen, nonjson_as_null=nonjson_as_null)
                for item in value
            ]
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
                (
                    k.encode('utf-8', 'replace').decode('utf-8')
                    if isinstance(k, str)
                    else str(k)
                ): sanitize_json(v, seen, nonjson_as_null=nonjson_as_null)
                for k, v in value.items()
            }
        finally:
            seen.discard(obj_id)
    if nonjson_as_null:
        return None
    return {'__nonjson__': type(value).__name__}


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    """Reconstruct and raise the typed Python exception returned by `tofu-runtime-ops-cli`."""
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust runtime ops op {op} failed')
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
    if error_type == 'FileExistsError':
        raise FileExistsError(message)
    if error_type == 'IsADirectoryError':
        raise IsADirectoryError(message)
    if error_type == 'NotADirectoryError':
        raise NotADirectoryError(message)
    if error_type == 'OSError':
        raise OSError(message)
    if error_type == 'RoutingRefusal':
        from lib.desktop.routing import RoutingRefusal
        raise RoutingRefusal(
            code=str(resp.get('code') or 'device_none'),
            message=message,
            agent=resp.get('agent'),
        )
    if error_type == 'NodeNotFound':
        from lib.desktop.node_registry import NodeNotFound
        raise NodeNotFound(message)
    if error_type == 'NodeStateError':
        from lib.desktop.node_registry import NodeStateError
        raise NodeStateError(message)
    if error_type == 'DeviceWaitNotFound':
        from lib.desktop.device_waits import DeviceWaitNotFound
        raise DeviceWaitNotFound(message)
    if error_type == 'PolicyNotFound':
        from lib.desktop.device_policy import PolicyNotFound
        raise PolicyNotFound(message)
    if error_type == 'StaleDevicePolicy':
        from lib.desktop.device_policy import StaleDevicePolicy
        raise StaleDevicePolicy(
            message,
            expected=resp.get('expected'),
            actual=resp.get('actual'),
        )
    if error_type == 'EgressUnavailable':
        from lib.desktop.egress import EgressUnavailable
        raise EgressUnavailable(
            message,
            reason=resp.get('reason'),
        )
    if error_type == 'UnknownEgressAgent':
        from lib.desktop.egress import UnknownEgressAgent
        raise UnknownEgressAgent(message)
    if error_type == 'QemuUnavailableError':
        from rootless_vm.qemu import QemuUnavailableError
        raise QemuUnavailableError(message)
    if error_type == 'GuestAgentError':
        from rootless_vm.guest_agent import GuestAgentError
        raise GuestAgentError(message)
    if error_type == 'CertificationRecordInvalid':
        from serverctl_pkg.engine_certification import CertificationRecordInvalid
        raise CertificationRecordInvalid(message)
    if error_type == 'EngineStoreFeaturesRefusedError':
        from serverctl_pkg.store_features import EngineStoreFeaturesRefusedError
        raise EngineStoreFeaturesRefusedError(message)
    if error_type == 'ExecutionSourceChanged':
        from serverctl_pkg.execution_plan import ExecutionSourceChanged
        raise ExecutionSourceChanged(message)
    raise ValueError(message)


def _encode_request(
    op: str,
    payload: dict[str, Any] | None,
    *,
    sanitize: bool,
    strict: bool,
) -> str:
    """Encode JSON-lines request OUTSIDE `_lock`."""
    body = (
        sanitize_json(payload)
        if sanitize and payload is not None
        else (payload or {})
    )
    frame = {'id': next(_REQ_COUNTER), 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
        return line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return _JSON_DUMPS(
            sanitize_json(frame), ensure_ascii=False, allow_nan=False
        )


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = True,
) -> Any:
    """Execute one pure-Rust `tofu-runtime-ops-cli jsonl` operation.

    `_lock` is acquired strictly around daemon lifecycle and pipe I/O
    (`stdin.write`/`stdin.flush`/`stdout.readline`) ONLY — JSON encoding and
    decoding always execute outside `_lock`.
    """
    line = _encode_request(op, payload, sanitize=sanitize, strict=strict)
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
            if not raw:
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise RuntimeError(
                    f'tofu-runtime-ops-cli exited while executing op={op}'
                )
            break
    if not raw:
        raise RuntimeError(f'tofu-runtime-ops-cli failed for op={op}')
    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
