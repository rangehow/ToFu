"""Fork-safe & GC-safe persistent JSON-lines bridge to pure-Rust `tofu-knowledge-studio-cli`.

Shared single-path Rust backend for:
  - `lib/translate/`
  - `lib/skills/`
  - `lib/knowledge/`
  - `lib/daily_report/`
  - `lib/optimizer/`

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-knowledge-studio-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/knowledge/_bin/tofu-knowledge-studio-cli`).
  4. Package build outputs (`packages/tofu-knowledge-studio/target/{release,debug}/tofu-knowledge-studio-cli`).
  5. Initial `PATH` lookup captured at import time.
  6. Automatic offline `cargo build --locked --offline --target-dir <cache> --bin tofu-knowledge-studio-cli`
     when `cargo` and `packages/tofu-knowledge-studio/Cargo.toml` are present.

Lock, GC & Import discipline:
  - Zero `lib.*` imports at module scope (preserves storage-free & startup boundaries).
  - Zero `os.environ` / `os.getenv` calls (zero new env knobs).
  - Fork-safe via `os.register_at_fork(after_in_child=_reset_after_fork)`.
  - `_lock` is held STRICTLY around daemon lifecycle and pipe `write`/`flush`/`readline`
    ONLY — NEVER across `_JSON_DUMPS`, `_JSON_LOADS`, `sanitize_json`, or `_encode_frame`.
  - `__del__` handlers enqueue stateful handle drops onto a lock-free `deque` via
    `queue_drop()`, pre-encoded outside `_lock` and flushed on the next RPC call.
  - Stdlib JSON codecs and `subprocess.{Popen,run}` captured at import time.
  - Fails closed with `RuntimeError` if no Rust binary is available — zero Python fallback.
"""

from __future__ import annotations

import atexit
import base64
from collections import deque
from collections.abc import Mapping
import itertools
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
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

# Bind stdlib codecs and subprocess primitives at import time so caller tests
# monkeypatching `subprocess.Popen` or `json` cannot break the internal daemon.
_JSON_DUMPS = json.dumps
_JSON_LOADS = json.loads
_SUBPROCESS_POPEN = subprocess.Popen
_SUBPROCESS_RUN = subprocess.run

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-knowledge-studio'
_BIN_NAME = (
    'tofu-knowledge-studio-cli.exe' if sys.platform == 'win32'
    else 'tofu-knowledge-studio-cli'
)

# Payloads larger than this threshold are handed off via a private temp file
# rather than base64-encoded into JSONL lines.
_TEMP_BYTES_THRESHOLD = 1_048_576

_lock = threading.Lock()
_explicit_bin: str = ''
_initial_path_bin: str = shutil.which('tofu-knowledge-studio-cli') or ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_pid: int = 0
_daemon_gen: int = 0
_daemon_proc: subprocess.Popen[str] | None = None
_req_id_counter = itertools.count(1)
_pending_drops: deque[tuple[str, dict[str, Any], int | None]] = deque()


def daemon_generation() -> int:
    """Monotonic generation counter bumped every time the Rust daemon starts."""
    return _daemon_gen


def queue_drop(
    op: str,
    payload: dict[str, Any],
    generation: int | None = None,
) -> None:
    """Queue a stateful handle drop to be flushed on the next RPC call (GC-safe, lock-free)."""
    _pending_drops.append((op, payload, generation))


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
    """Override the `tofu-knowledge-studio-cli` executable path programmatically."""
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
    if _cached_auto_bin:
        if _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ''
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-knowledge-studio-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-knowledge-studio-cli-build.lock'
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
                    'tofu-knowledge-studio-cli',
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
                '[KnowledgeRustBridge] cargo build failed (rc=%s): %s',
                proc.returncode,
                (proc.stderr or '')[-400:],
            )
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-knowledge-studio-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-knowledge-studio-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-knowledge-studio-cli')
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
        'Rust tofu-knowledge-studio-cli binary not found on PATH or in '
        'packages/tofu-knowledge-studio/target'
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
            logger.debug(
                '[KnowledgeStudioRustBridge] graceful daemon shutdown failed: %s',
                exc,
            )
            try:
                proc.kill()
            except OSError as kill_exc:
                logger.debug(
                    '[KnowledgeStudioRustBridge] daemon kill failed: %s',
                    kill_exc,
                )


def _reset_after_fork() -> None:
    """Discard inherited parent lock, pipe handles, and queued drops in forked children."""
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
    nonjson_as_null: bool = False,
) -> Any:
    """Convert Python values cleanly into finite UTF-8 JSON values."""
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
            value if math.isfinite(value)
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


def raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    """Reconstruct and raise the typed Python exception returned by `tofu-knowledge-studio-cli`."""
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust knowledge-studio op {op} failed')
    if error_type == 'BadRequest':
        from lib.error_envelope import BadRequest
        raise BadRequest(message, field=str(resp.get('field') or ''))
    if error_type == 'KnowledgeIngestError':
        from lib.knowledge.ingest import KnowledgeIngestError
        raise KnowledgeIngestError(message)
    if error_type == 'KnowledgeImageError':
        from lib.knowledge.assets import KnowledgeImageError
        raise KnowledgeImageError(message)
    if error_type == 'OcrWorkerError':
        from lib.knowledge.ocr import OcrWorkerError
        raise OcrWorkerError(
            message,
            error_type=str(resp.get('worker_error_type') or 'OcrWorkerError'),
        )
    if error_type == 'InstallerError':
        from lib.skills.installer import InstallerError
        raise InstallerError(message)
    if error_type == 'CatalogInstallError':
        from lib.skills.catalog_install import CatalogInstallError
        raise CatalogInstallError(
            message,
            code=str(resp.get('code') or 'catalog_error'),
            http_status=resp.get('http_status'),
        )
    if error_type == 'OnlineCatalogError':
        from lib.skills.online_catalog import OnlineCatalogError
        raise OnlineCatalogError(
            message,
            code=str(resp.get('code') or 'online_catalog_error'),
            http_status=resp.get('http_status'),
            retry_after=resp.get('retry_after'),
        )
    if error_type == 'SkillSelectionError':
        from lib.skills.activation import SkillSelectionError
        raise SkillSelectionError(message)
    if error_type == 'MTSkillsCLIError':
        from lib.skills.automation.mtskills_cli import MTSkillsCLIError
        raise MTSkillsCLIError(
            message,
            timed_out=bool(resp.get('timed_out', False)),
            cancelled=bool(resp.get('cancelled', False)),
            output_limited=bool(resp.get('output_limited', False)),
            exit_code=resp.get('exit_code'),
        )
    if error_type == 'SegmentBatchValidationError':
        from lib.translate.runtime._segments import _SegmentBatchValidationError
        raise _SegmentBatchValidationError(message)
    if error_type == 'JsonStoreReadError':
        from lib.json_store import JsonStoreReadError
        raise JsonStoreReadError(message)
    if error_type == 'PermissionError':
        raise PermissionError(message)
    if error_type == 'FileNotFoundError':
        raise FileNotFoundError(message)
    if error_type == 'OSError':
        raise OSError(message)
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


def _drain_pending_drop_lines() -> list[tuple[str, int | None]]:
    """Drain and pre-serialize queued handle drops OUTSIDE `_lock`."""
    items: list[tuple[str, int | None]] = []
    while True:
        try:
            drop_op, drop_payload, drop_gen = _pending_drops.popleft()
        except IndexError:
            break
        items.append((
            _encode_frame(
                drop_op, drop_payload, nonjson_as_null=True, strict=False
            ),
            drop_gen,
        ))
    return items


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    nonjson_as_null: bool = False,
    strict: bool = False,
) -> Any:
    """Execute one pure-Rust `tofu-knowledge-studio-cli jsonl` operation.

    `_lock` is held strictly around subprocess lifecycle and pipe I/O ONLY —
    all JSON encoding and decoding happen outside the lock to prevent
    GC/finalizer reentrancy deadlocks.
    """
    if sanitize and payload is not None:
        body: Any = sanitize_json(payload, nonjson_as_null=nonjson_as_null)
    else:
        body = payload or {}
    line = _encode_frame(op, body, nonjson_as_null=nonjson_as_null, strict=strict)
    wire = line + '\n'
    drop_items = _drain_pending_drop_lines()

    raw = ''
    for attempt in range(2):
        with _lock:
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
                    f'tofu-knowledge-studio-cli exited while executing op={op}'
                )
        break

    if not raw:
        raise RuntimeError(f'tofu-knowledge-studio-cli failed for op={op}')

    resp = _JSON_LOADS(raw)
    if not resp.get('ok'):
        raise_rpc_error(resp, op)
    return resp.get('result')


def call_with_bytes(
    op: str,
    raw: bytes,
    extra: dict[str, Any] | None = None,
    *,
    path_key: str = 'path',
    b64_key: str = 'bytes_b64',
    threshold: int = _TEMP_BYTES_THRESHOLD,
) -> Any:
    """Invoke a Rust op with binary input, using a temp file above `threshold` bytes."""
    payload = dict(extra) if extra else {}
    if len(raw) <= threshold:
        payload[b64_key] = base64.b64encode(raw).decode('ascii')
        return call(op, payload)
    fd, tmp_path = tempfile.mkstemp(prefix='tofu-ks-bytes-')
    try:
        with os.fdopen(fd, 'wb') as stream:
            stream.write(raw)
        payload[path_key] = tmp_path
        return call(op, payload)
    finally:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass


bridge = sys.modules[__name__]
