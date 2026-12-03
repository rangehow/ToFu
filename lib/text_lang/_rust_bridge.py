"""Stdlib-only, fork-safe, GC-safe, Green-Spine-hardened JSONL bridge to pure-Rust `tofu-lib-tail-cli`.

Shared bridge for all 35 `lib/*` tail subpackages (Phase 5 Wave 13F):
  * 100% Python stdlib imports ONLY (zero `lib.*` imports, zero third-party deps).
  * Zero side effects on import (lazy daemon startup on first actual RPC call only).
  * Zero new environment variables (`scripts/check_config_knobs.py` clean).
  * Discovery order:
      1. Explicit programmatic override via `set_cli_bin(path)` (fail-closed if invalid).
      2. `tofu-lib-tail-cli` on `PATH` (`shutil.which`).
      3. Bundled sibling executable (`lib/_bin/tofu-lib-tail-cli`), when fresh.
      4. Crate build outputs (`packages/tofu-lib-tail/target/{release,debug}/tofu-lib-tail-cli`),
         verified fresh against `_rust_sources_mtime()`.
      5. Automatic offline `cargo build --locked --offline --target-dir <cache_dir>
         --bin tofu-lib-tail-cli` scoped by `sha256(_RUST_DIR)[:12]` and serialized
         with `fcntl.flock`, re-checking `_rust_sources_mtime()` freshness.
  * Lock & GC invariants:
      - `_lock` is held STRICTLY around pipe `stdin.write`/`flush`/`stdout.readline`
        and daemon lifecycle ONLY — NEVER across `_JSON_DUMPS`, `_JSON_LOADS`,
        `sanitize_json`, or `_encode_request`.
      - Stdlib `json.dumps`, `json.loads`, and `subprocess.Popen` are bound at
        import time so caller monkeypatches cannot break the RPC pipe.
      - Fork-safe via `os.register_at_fork(after_in_child=_reset_after_fork)` and PID checks.
      - Zero `__del__` methods anywhere in this bridge.
      - Fail-closed `RuntimeError` when no executable binary is available — zero
        Python fallback implementations.
"""

from __future__ import annotations

import atexit
from collections import deque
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

try:
    import fcntl as _fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    _fcntl = None  # type: ignore[assignment]

_CANONICAL_ALIAS = '_tofu_lib_tail_rust_bridge'

if __name__ != _CANONICAL_ALIAS and _CANONICAL_ALIAS in sys.modules:
    # Reuse the already-loaded canonical bridge singleton so callers loaded via
    # `lib.server_boot._tail_bridge` (without eagerly importing `lib.text_lang`)
    # and callers importing `lib.text_lang._rust_bridge` share one daemon & lock.
    sys.modules[__name__] = sys.modules[_CANONICAL_ALIAS]
else:
    _PKG_DIR = Path(__file__).resolve().parent
    _LIB_DIR = _PKG_DIR.parent
    _REPO_ROOT = _LIB_DIR.parent
    _RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-lib-tail'
    _BIN_NAME = (
        'tofu-lib-tail-cli.exe' if sys.platform == 'win32' else 'tofu-lib-tail-cli'
    )

    # Bind stdlib codecs and subprocess constructors at import time so monkeypatching
    # in caller tests cannot interfere with the internal pure-Rust RPC daemon.
    _JSON_DUMPS = json.dumps
    _JSON_LOADS = json.loads
    _SUBPROCESS_POPEN = subprocess.Popen

    _REQ_COUNTER = itertools.count(1)
    _lock = threading.Lock()
    _explicit_bin: str = ''
    _cached_auto_bin: str = ''
    _daemon_bin: str = ''
    _daemon_pid: int = 0
    _daemon_gen: int = 0
    _daemon_proc: subprocess.Popen[str] | None = None
    _pending_drops: deque[tuple[str, dict[str, Any], int | None]] = deque()

    def daemon_generation() -> int:
        """Monotonic generation counter bumped every time the Rust daemon starts."""
        return _daemon_gen

    def daemon_pid() -> int | None:
        """Return the PID of the currently alive persistent Rust daemon, if any."""
        with _lock:
            if (
                _daemon_proc is not None
                and _daemon_pid == os.getpid()
                and _daemon_proc.poll() is None
            ):
                return _daemon_proc.pid
            return None

    def queue_drop(
        op: str,
        payload: dict[str, Any],
        generation: int | None = None,
    ) -> None:
        """Enqueue a stateful handle drop to be flushed on the next RPC call (lock-free)."""
        _pending_drops.append((op, payload, generation))

    def _is_exec(path: Path) -> bool:
        try:
            return path.is_file() and os.access(path, os.X_OK)
        except OSError:
            return False

    def _rust_sources_mtime() -> float:
        latest = 0.0
        for candidate in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock'):
            try:
                if candidate.is_file():
                    latest = max(latest, candidate.stat().st_mtime)
            except OSError:
                pass
        src_dir = _RUST_DIR / 'src'
        if src_dir.is_dir():
            for path in src_dir.rglob('*.rs'):
                try:
                    latest = max(latest, path.stat().st_mtime)
                except OSError:
                    pass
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

    def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
        """Override the `tofu-lib-tail-cli` executable path programmatically."""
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
        if _cached_auto_bin and _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ''
        cargo = shutil.which('cargo')
        if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
            return ''
        repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
        cache_dir = Path(tempfile.gettempdir()) / f'tofu-lib-tail-cli-cache-{repo_hash}'
        candidate = cache_dir / 'debug' / _BIN_NAME
        if _is_fresh(candidate, sources_mtime):
            _cached_auto_bin = str(candidate)
            return _cached_auto_bin
        try:
            cache_dir.mkdir(parents=True, exist_ok=True)
        except OSError:
            return ''
        lock_path = cache_dir / '.build.lock'
        with lock_path.open('a+', encoding='utf-8') as lock_file:
            if _fcntl is not None:
                _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_EX)
            try:
                sources_mtime = _rust_sources_mtime()
                if _is_fresh(candidate, sources_mtime):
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
                        'tofu-lib-tail-cli',
                    ],
                    cwd=str(_RUST_DIR),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if proc.returncode == 0 and _is_exec(candidate):
                    _cached_auto_bin = str(candidate)
                    return _cached_auto_bin
                return ''
            finally:
                if _fcntl is not None:
                    _fcntl.flock(lock_file.fileno(), _fcntl.LOCK_UN)

    def resolve_cli_bin() -> str:
        """Resolve the pure-Rust `tofu-lib-tail-cli` binary or fail closed."""
        if _explicit_bin:
            p = Path(_explicit_bin).expanduser()
            if _is_exec(p):
                return str(p)
            raise RuntimeError(
                f'Explicit tofu-lib-tail-cli binary is not executable: {_explicit_bin!r}'
            )
        on_path = shutil.which('tofu-lib-tail-cli')
        if on_path and _is_exec(Path(on_path)):
            return on_path
        sources_mtime = _rust_sources_mtime()
        bundled = _LIB_DIR / '_bin' / _BIN_NAME
        if _is_fresh(bundled, sources_mtime):
            return str(bundled)
        for candidate in (
            _RUST_DIR / 'target' / 'release' / _BIN_NAME,
            _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
        ):
            if _is_fresh(candidate, sources_mtime):
                return str(candidate)
        built = _auto_build_cli()
        if built:
            return built
        raise RuntimeError(
            'Rust tofu-lib-tail-cli binary not found on PATH or in '
            'packages/tofu-lib-tail/target'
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
    ) -> str:
        """Encode a JSON-lines request OUTSIDE `_lock`."""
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

    def _drain_pending_drop_lines() -> list[tuple[str, int | None]]:
        """Drain and pre-serialize queued handle drops OUTSIDE `_lock`."""
        items: list[tuple[str, int | None]] = []
        while True:
            try:
                drop_op, drop_payload, drop_gen = _pending_drops.popleft()
            except IndexError:
                break
            items.append((
                _encode_request(drop_op, drop_payload, sanitize=True, strict=False),
                drop_gen,
            ))
        return items

    class RustRpcError(RuntimeError):
        """Structured domain error returned by `tofu-lib-tail-cli`."""

        def __init__(
            self,
            error_type: str,
            message: str,
            extra: dict[str, Any] | None = None,
        ) -> None:
            super().__init__(message)
            self.error_type = error_type
            self.message = message
            self.extra = extra or {}

    def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
        error_type = str(resp.get('error_type') or 'ValueError')
        message = str(resp.get('error') or f'Rust lib_tail op {op} failed')
        if error_type == 'ValueError':
            raise ValueError(message)
        if error_type == 'TypeError':
            raise TypeError(message)
        if error_type == 'KeyError':
            raise KeyError(message)
        if error_type == 'RuntimeError':
            raise RuntimeError(message)
        if error_type == 'PermissionError':
            raise PermissionError(message)
        if error_type == 'LookupError':
            raise LookupError(message)
        if error_type == 'FileNotFoundError':
            raise FileNotFoundError(message)
        if error_type == 'OverflowError':
            raise OverflowError(message)
        extra = {
            k: v
            for k, v in resp.items()
            if k not in {'ok', 'id', 'error', 'error_type'}
        }
        raise RustRpcError(error_type, message, extra)

    def call(
        op: str,
        payload: dict[str, Any] | None = None,
        *,
        sanitize: bool = False,
        strict: bool = True,
    ) -> Any:
        """Execute one pure-Rust `tofu-lib-tail-cli jsonl` operation.

        `_lock` is acquired strictly around subprocess lifecycle and pipe I/O ONLY —
        all JSON encoding and decoding happen outside the lock to prevent
        GC/finalizer reentrancy deadlocks.
        """
        line = _encode_request(op, payload, sanitize=sanitize, strict=strict)
        wire = line + '\n'
        drop_items = _drain_pending_drop_lines()

        raw = ''
        with _lock:
            for attempt in range(2):
                proc = _ensure_daemon_locked()
                cur_gen = _daemon_gen
                assert proc.stdin is not None and proc.stdout is not None
                try:
                    for drop_line, drop_gen in drop_items:
                        if drop_gen is not None and drop_gen != cur_gen:
                            continue
                        proc.stdin.write(drop_line + '\n')
                        proc.stdin.flush()
                        proc.stdout.readline()
                    drop_items = []
                    proc.stdin.write(wire)
                    proc.stdin.flush()
                    raw = proc.stdout.readline()
                except (BrokenPipeError, OSError):
                    _close_daemon_locked()
                    drop_items = []
                    if attempt == 0:
                        continue
                    raise
                if not raw:
                    _close_daemon_locked()
                    drop_items = []
                    if attempt == 0:
                        continue
                    raise RuntimeError(
                        f'tofu-lib-tail-cli exited while executing op={op}'
                    )
                break

        if not raw:
            raise RuntimeError(f'tofu-lib-tail-cli failed for op={op}')
        resp = _JSON_LOADS(raw)
        if not resp.get('ok'):
            _raise_rpc_error(resp, op)
        return resp.get('result')

    bridge = sys.modules[__name__]
    sys.modules.setdefault(_CANONICAL_ALIAS, bridge)
