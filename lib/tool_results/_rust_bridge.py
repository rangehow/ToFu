"""Fork-safe & GC-safe persistent JSONL bridge to pure-Rust `tofu-mcp-and-tooling-cli`.

Shared across `lib/tool_results/`, `lib/tool_input_repair/`, `lib/model_info/`,
`lib/token_counter/`, `lib/provider/`, and `lib/mcp/`.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-mcp-and-tooling-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/tool_results/_bin/tofu-mcp-and-tooling-cli`).
  4. Crate build outputs (`packages/tofu-mcp-and-tooling/target/{release,debug}/tofu-mcp-and-tooling-cli`)
     verified fresh against `_rust_sources_mtime()`.
  5. Initial `PATH` lookup captured at import time.
  6. Automatic offline `cargo build --locked --offline --target-dir <cache>
     --bin tofu-mcp-and-tooling-cli` scoped by `sha256(_RUST_DIR)[:12]` with
     source-mtime freshness verification.

Lock & GC discipline:
  * `_lock` is held STRICTLY around pipe `write`/`flush`/`readline` and daemon
    lifecycle ONLY — NEVER across `_JSON_DUMPS`, `_JSON_LOADS`, or
    `sanitize_json` (prevents GC finalizer re-entry deadlocks).
  * Fork-safe via `os.register_at_fork(after_in_child=_reset_after_fork)` and
    PID checks.
  * Zero `__del__` bridge calls anywhere.
  * Stdlib JSON codecs and subprocess entry points bound at import time.
  * Standard library imports only (no heavy host-layer import side effects).
  * Fail-closed `RuntimeError` when the binary is absent/unexecutable — zero
    Python fallback implementations.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX
    fcntl = None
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

logger = logging.getLogger(__name__)

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-mcp-and-tooling'
_BIN_NAME = (
    'tofu-mcp-and-tooling-cli.exe'
    if sys.platform == 'win32'
    else 'tofu-mcp-and-tooling-cli'
)

# Bind stdlib codecs and subprocess entry points at import time so caller tests
# monkeypatching `json` or `subprocess` cannot disrupt internal Rust RPC calls.
_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen
_SUBPROCESS_RUN = subprocess.run

_REQ_COUNTER = itertools.count(1)
_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-mcp-and-tooling-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def daemon_pid() -> int:
    """PID of the currently resident Rust daemon process, or 0 if not started."""
    with _lock:
        if _daemon_proc is not None and _daemon_proc.poll() is None:
            return int(_daemon_proc.pid or 0)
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
        for pattern in ('*.rs', '*.json'):
            for path in src_dir.rglob(pattern):
                latest = max(latest, path.stat().st_mtime)
    return latest


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-mcp-and-tooling-cli` executable path programmatically."""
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
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-mcp-and-tooling-cli-cache-{repo_hash}'
    candidate = cache_dir / 'debug' / _BIN_NAME
    if _is_exec(candidate) and candidate.stat().st_mtime >= sources_mtime:
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_fd = None
    if fcntl is not None:
        lock_fd = os.open(
            str(cache_dir / '.build.lock'), os.O_CREAT | os.O_RDWR, 0o600
        )
        fcntl.flock(lock_fd, fcntl.LOCK_EX)
    try:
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
                'tofu-mcp-and-tooling-cli',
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
            '[McpToolingRustBridge] cargo build failed (rc=%s): %s',
            proc.returncode,
            (proc.stderr or '')[-400:],
        )
        return ''
    finally:
        if lock_fd is not None:
            try:
                fcntl.flock(lock_fd, fcntl.LOCK_UN)
            finally:
                os.close(lock_fd)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-mcp-and-tooling-cli` binary or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-mcp-and-tooling-cli binary is not executable: {_explicit_bin!r}'
        )
    on_path = shutil.which('tofu-mcp-and-tooling-cli')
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
        'Rust tofu-mcp-and-tooling-cli binary not found on PATH or in '
        'packages/tofu-mcp-and-tooling/target'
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
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
    ):
        return _daemon_proc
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


def sanitize_json(value: Any, _seen: set[int] | None = None) -> Any:
    """Convert non-JSON Python values cleanly into finite UTF-8 JSON values."""
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return value.encode('utf-8', 'replace').decode('utf-8')
    if isinstance(value, os.PathLike):
        return os.fspath(value)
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
                (
                    k.encode('utf-8', 'replace').decode('utf-8')
                    if isinstance(k, str)
                    else str(k)
                ): sanitize_json(v, seen)
                for k, v in value.items()
            }
        finally:
            seen.discard(obj_id)
    return None


def _encode_request(
    op: str,
    payload: dict[str, Any] | None,
    *,
    sanitize: bool,
    strict: bool,
) -> tuple[int, str]:
    """Encode JSON-lines request OUTSIDE `_lock`."""
    body = (
        sanitize_json(payload)
        if sanitize and payload is not None
        else (payload or {})
    )
    req_id = next(_REQ_COUNTER)
    frame = {'id': req_id, 'op': op, 'payload': body}
    try:
        line = _JSON_DUMPS(frame, ensure_ascii=False, allow_nan=False)
        line.encode('utf-8')
        return req_id, line
    except (TypeError, ValueError, UnicodeEncodeError):
        if strict:
            raise
        return req_id, _JSON_DUMPS(
            sanitize_json(frame), ensure_ascii=False, allow_nan=False
        )


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust op {op} failed')
    if error_type == 'StorageError':
        from lib.storage.errors import StorageError
        raise StorageError(str(resp.get('code') or 'database_protocol_error'), message)
    if error_type == 'MediaFactError':
        from lib.model_info.media_facts import MediaFactError
        raise MediaFactError(message, field=str(resp.get('field') or ''))
    if error_type == 'TokenUnitFactError':
        from lib.model_info.token_units import TokenUnitFactError
        raise TokenUnitFactError(message, field=str(resp.get('field') or ''))
    if error_type == 'ProviderTemplateRecipeError':
        from lib.provider.provider_template_recipes import ProviderTemplateRecipeError
        raise ProviderTemplateRecipeError(message)
    if error_type == 'LocalCredentialError':
        from lib.provider.local_credentials import LocalCredentialError
        raise LocalCredentialError(message)
    if error_type == 'MCPDocumentError':
        from lib.mcp.documents import MCPDocumentError
        raise MCPDocumentError(message)
    if error_type == 'MCPDeclarationError':
        from lib.storage_contracts.tool_errors import MCPDeclarationError
        raise MCPDeclarationError(message)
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
    strict: bool = True,
) -> Any:
    """Execute one pure-Rust `tofu-mcp-and-tooling-cli jsonl` operation.

    `_lock` is acquired strictly around pipe I/O (`write`/`flush`/`readline`)
    and daemon startup/restart; JSON encoding and decoding always execute
    outside `_lock`.
    """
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
                raise RuntimeError(
                    f'tofu-mcp-and-tooling-cli exited while executing op={op}'
                )
            break
    if not raw:
        raise RuntimeError(f'tofu-mcp-and-tooling-cli failed for op={op}')
    resp = _JSON_LOADS(raw)
    if resp.get('id') != req_id:
        with _lock:
            _close_daemon_locked()
        raise RuntimeError(
            f'tofu-mcp-and-tooling-cli protocol desync for op={op} '
            f'(expected id={req_id}, got {resp.get("id")!r})'
        )
    if not resp.get('ok'):
        _raise_rpc_error(resp, op)
    return resp.get('result')


bridge = sys.modules[__name__]
