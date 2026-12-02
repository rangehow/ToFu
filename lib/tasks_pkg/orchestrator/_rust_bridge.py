"""Fork-safe, GC-safe persistent JSON-lines bridge to `tofu-tasks-runtime-cli`.

Discovery order (zero new environment variables, zero `dict(os.environ)`):
  1. Explicit `set_cli_bin(path)` override.
  2. `tofu-tasks-runtime-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/tasks_pkg/orchestrator/_bin/tofu-tasks-runtime-cli`).
  4. Package build outputs (`packages/tofu-tasks-runtime/target/{release,debug}/tofu-tasks-runtime-cli`).
  5. Workspace build outputs (`target/{release,debug}/tofu-tasks-runtime-cli`).
  6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-tasks-runtime-cli`
     when `cargo` and `packages/tofu-tasks-runtime/Cargo.toml` exist.

Concurrency & GC-safety invariants:
  - `_lock` is held STRICTLY around pipe `write`/`flush`/`readline` and daemon
    process lifecycle; NEVER across `json.dumps` / `json.loads` / payload
    sanitization, preventing cyclic-GC finalizer re-entrancy deadlocks.
  - Stdlib `json.dumps` / `json.loads` are bound at import time so monkeypatching
    `json` in callers/tests cannot corrupt IPC framing.
  - Fails closed with `RuntimeError` if no Rust binary is available; there is no
    pure-Python fallback engine.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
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
_REPO_ROOT = _PKG_DIR.parents[2]
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-tasks-runtime'
_BIN_NAME = (
    'tofu-tasks-runtime-cli.exe'
    if sys.platform == 'win32'
    else 'tofu-tasks-runtime-cli'
)

# Bind stdlib JSON codecs at import time so test monkeypatches on `json`
# never affect internal Rust RPC framing.
_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads

_lock = threading.Lock()
_req_ids = itertools.count(1)
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen | None = None


class RustRpcError(ValueError):
    """Structured error returned by `tofu-tasks-runtime-cli`."""

    def __init__(self, message: str, *, error_type: str = 'ValueError', code: str = ''):
        super().__init__(message)
        self.error_type = error_type
        self.code = code


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon restarts."""
    with _lock:
        return _daemon_gen


def reset_daemon() -> None:
    """Terminate the current persistent JSON-lines daemon so the next call respawns it."""
    with _lock:
        _close_daemon_locked()


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-tasks-runtime-cli` executable path programmatically."""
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


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if (
        _cached_auto_bin
        and _is_exec(Path(_cached_auto_bin))
        and Path(_cached_auto_bin).stat().st_mtime >= sources_mtime
    ):
        return _cached_auto_bin
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-tasks-runtime-cli-cache-{repo_hash}'
    for profile in ('release', 'debug'):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_exec(candidate) and candidate.stat().st_mtime >= sources_mtime:
            _cached_auto_bin = str(candidate)
            return _cached_auto_bin
    debug_candidate = cache_dir / 'debug' / _BIN_NAME
    proc = subprocess.run(
        [
            cargo,
            'build',
            '--locked',
            '--offline',
            '--target-dir',
            str(cache_dir),
            '--bin',
            'tofu-tasks-runtime-cli',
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


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-tasks-runtime-cli` executable path; fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-tasks-runtime-cli binary is not executable: {_explicit_bin!r}'
        )
    on_path = shutil.which('tofu-tasks-runtime-cli')
    if on_path and _is_exec(Path(on_path)):
        return on_path
    for candidate in (
        _PKG_DIR / '_bin' / _BIN_NAME,
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'release' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_exec(candidate):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError(
        'Rust tofu-tasks-runtime-cli binary not found on PATH or in '
        'packages/tofu-tasks-runtime/target'
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc = _daemon_proc
    pid = _daemon_pid
    _daemon_proc = None
    _daemon_bin = ''
    _daemon_pid = 0
    if proc is not None and pid == os.getpid():
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except (OSError, ValueError, subprocess.SubprocessError):
            try:
                proc.kill()
            except OSError:
                pass


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked(binary: str) -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_gen
    cur_pid = os.getpid()
    if (
        _daemon_proc is not None
        and _daemon_pid == cur_pid
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
    ):
        return _daemon_proc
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
    _daemon_pid = cur_pid
    _daemon_gen += 1
    return _daemon_proc


def _sanitize_json(value: Any) -> Any:
    """Coerce non-JSON Python values cleanly when fast `json.dumps` fails."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, (list, tuple)):
        return [_sanitize_json(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return [_sanitize_json(item) for item in sorted(value, key=str)]
    if isinstance(value, Mapping):
        return {str(k): _sanitize_json(v) for k, v in value.items()}
    return str(value)


def _dumps_request(
    req_id: int, op: str, payload: dict[str, Any], *, strict_json: bool = False
) -> str:
    body = {'id': req_id, 'op': op, 'payload': payload}
    sanitized: dict[str, Any] | None = None
    try:
        line = _JSON_DUMPS(body, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError):
        if strict_json:
            raise
        sanitized = {'id': req_id, 'op': op, 'payload': _sanitize_json(payload)}
        line = _JSON_DUMPS(sanitized, ensure_ascii=False, allow_nan=False)
    try:
        line.encode('utf-8')
    except UnicodeEncodeError:
        if strict_json:
            raise
        line = _JSON_DUMPS(
            sanitized if sanitized is not None else body,
            ensure_ascii=True,
            allow_nan=False,
        )
    return line


def _exchange_pipe(binary: str, wire_line: str, op: str) -> str:
    """Hold `_lock` STRICTLY around pipe write/flush/readline and process spawn."""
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
                raise RuntimeError(
                    f'tofu-tasks-runtime-cli exited while executing op={op}'
                )
            return raw
    raise RuntimeError(f'tofu-tasks-runtime-cli failed for op={op}')


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    strict_json: bool = False,
) -> Any:
    """Execute one pure-Rust `tofu-tasks-runtime-cli jsonl` RPC operation."""
    # Serialize outside `_lock` so cyclic GC during JSON allocation can never
    # deadlock against `_lock`.
    binary = resolve_cli_bin()
    req_id = next(_req_ids)
    wire_line = _dumps_request(
        req_id,
        op,
        payload if payload is not None else {},
        strict_json=strict_json,
    ) + '\n'
    raw = _exchange_pipe(binary, wire_line, op)
    # Deserialize outside `_lock` for the same GC-safety invariant.
    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        err_type = str(resp.get('error_type') or 'ValueError')
        msg = str(resp.get('error') or f'Rust op {op} failed')
        code = str(resp.get('code') or '')
        if err_type == 'KeyError':
            raise KeyError(msg)
        if err_type == 'RuntimeError':
            raise RuntimeError(msg)
        raise RustRpcError(msg, error_type=err_type, code=code)
    return resp.get('result')
