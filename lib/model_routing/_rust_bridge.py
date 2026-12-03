"""Persistent JSON-lines bridge to the pure-Rust `tofu-model-routing-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)` override.
  2. `tofu-model-routing-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/model_routing/_bin/tofu-model-routing-cli`).
  4. Package build outputs (`packages/tofu-model-routing/target/{release,debug}/tofu-model-routing-cli`).
  5. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-model-routing-cli`
     into a cached temp target directory when `cargo` and `packages/tofu-model-routing/Cargo.toml` exist.

Fails closed with `RuntimeError` if no Rust binary can be resolved; there is no
dual pure-Python fallback implementation.
"""

from __future__ import annotations

import atexit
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
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]

from lib.log import get_logger

logger = get_logger(__name__)

_MOD_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _MOD_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / "packages" / "tofu-model-routing"
_BIN_NAME = "tofu-model-routing-cli.exe" if sys.platform == "win32" else "tofu-model-routing-cli"

_lock = threading.Lock()
_explicit_bin: str = ""
_cached_auto_bin: str = ""
_daemon_bin: str = ""
_daemon_pid: int = 0
_daemon_proc: subprocess.Popen | None = None
_daemon_generation: int = 0
_req_ids = itertools.count(1)
_pending_drops: list[tuple[str, int, int]] = []


def queue_drop(op: str, handle: int, gen: int) -> None:
    """Enqueue a Rust handle drop safely from GC finalizers without acquiring `_lock`."""
    _pending_drops.append((op, handle, gen))


def _reset_after_fork() -> None:
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc = None
    _daemon_bin = ""
    _daemon_pid = 0
    _pending_drops.clear()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_after_fork)


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


def _rust_sources_mtime() -> float:
    latest = 0.0
    for candidate in (_RUST_DIR / "Cargo.toml", _RUST_DIR / "Cargo.lock"):
        if candidate.is_file():
            latest = max(latest, candidate.stat().st_mtime)
    src_dir = _RUST_DIR / "src"
    if src_dir.is_dir():
        for path in src_dir.rglob("*.rs"):
            latest = max(latest, path.stat().st_mtime)
    return latest


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    for profile in ("release", "debug"):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    return ""


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-model-routing-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ""
        _close_daemon_locked()


def daemon_generation() -> int:
    """Monotonic generation counter incremented whenever the daemon restarts."""
    with _lock:
        return _daemon_generation


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin:
        if _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ""
    cargo = shutil.which("cargo")
    if not cargo or not (_RUST_DIR / "Cargo.toml").is_file():
        return ""
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode("utf-8")).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f"tofu-model-routing-cli-rust-cache-{repo_hash}"
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / ".tofu-model-routing-cli-build.lock"
    debug_candidate = cache_dir / "debug" / _BIN_NAME
    with lock_path.open("a+", encoding="utf-8") as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
            if fresh:
                _cached_auto_bin = fresh
                return _cached_auto_bin
            proc = subprocess.run(
                [
                    cargo, "build", "--locked", "--offline", "--no-default-features",
                    "--target-dir", str(cache_dir), "--bin", "tofu-model-routing-cli",
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            return ""
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-model-routing-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f"Explicit tofu-model-routing-cli binary is not executable: {_explicit_bin!r}"
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which("tofu-model-routing-cli")
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _MOD_DIR / "_bin" / _BIN_NAME
    for candidate in (
        bundled,
        _RUST_DIR / "target" / "release" / _BIN_NAME,
        _RUST_DIR / "target" / "debug" / _BIN_NAME,
        _REPO_ROOT / "target" / "release" / _BIN_NAME,
        _REPO_ROOT / "target" / "debug" / _BIN_NAME,
    ):
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    if shutil.which("cargo") is None:
        if on_path and _is_exec(Path(on_path)):
            return on_path
        if _is_exec(bundled):
            return str(bundled)
    raise RuntimeError(
        "Rust tofu-model-routing-cli binary not found on PATH or in "
        "packages/tofu-model-routing/target"
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc, old_pid = _daemon_proc, _daemon_pid
    _daemon_proc, _daemon_bin, _daemon_pid = None, "", 0
    if proc is not None and old_pid == os.getpid():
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
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_generation
    binary = resolve_cli_bin()
    pid = os.getpid()
    if (
        _daemon_proc is not None
        and _daemon_pid == pid
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
    ):
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, "jsonl"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    _daemon_bin = binary
    _daemon_pid = pid
    _daemon_generation += 1
    return _daemon_proc


def _sanitize_nonstandard(value: Any) -> Any:
    """Tag non-finite floats and non-JSON containers only when fast dumps fails."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            tag = "nan" if math.isnan(value) else ("inf" if value > 0 else "-inf")
            return {"__tofu_nonfinite__": tag}
        return value
    if isinstance(value, list):
        return [_sanitize_nonstandard(item) for item in value]
    if isinstance(value, tuple):
        return {"__tofu_tuple__": [_sanitize_nonstandard(item) for item in value]}
    if isinstance(value, dict):
        if all(isinstance(k, str) for k in value):
            return {k: _sanitize_nonstandard(v) for k, v in value.items()}
        return {
            "__tofu_nonstring_dict__": [
                [_sanitize_nonstandard(k), _sanitize_nonstandard(v)]
                for k, v in value.items()
            ]
        }
    if hasattr(value, "items"):
        return _sanitize_nonstandard(dict(value))
    return {"__tofu_opaque__": type(value).__name__}


def _dumps_request(req_id: int, op: str, payload: dict[str, Any]) -> str:
    body = {"id": req_id, "op": op, "payload": payload}
    try:
        line = json.dumps(body, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError):
        line = json.dumps(
            {"id": req_id, "op": op, "payload": _sanitize_nonstandard(payload)},
            ensure_ascii=False,
            allow_nan=False,
        )
    line.encode("utf-8")
    return line


def _raise_rpc_error(op: str, resp: dict[str, Any]) -> None:
    message = str(resp.get("error") or f"Rust op {op} failed")
    err_type = resp.get("error_type")
    if err_type == "NativeRouteError":
        from lib.model_routing.native_route import NativeRouteError

        raise NativeRouteError(str(resp.get("kind") or "native_route_unavailable"))
    if err_type == "ModelRoutingError":
        from lib.model_routing.domain import ModelRoutingError

        raise ModelRoutingError(
            message,
            kind=str(resp.get("kind") or "model_routing_invalid"),
            field=str(resp.get("field") or ""),
            candidates=resp.get("candidates") or None,
        )
    raise ValueError(message)


def _prepare_pending_drops() -> list[tuple[int, str]]:
    """Pop and pre-serialize pending handle drops outside `_lock`."""
    if not _pending_drops:
        return []
    batch: list[tuple[str, int, int]] = []
    while _pending_drops:
        try:
            batch.append(_pending_drops.pop())
        except IndexError:
            break
    return [
        (gen, _dumps_request(next(_req_ids), drop_op, {"handle": handle}))
        for drop_op, handle, gen in batch
    ]


def call(op: str, payload: dict[str, Any] | None = None) -> Any:
    """Execute one pure-Rust `tofu-model-routing-cli jsonl` operation."""
    line = _dumps_request(next(_req_ids), op, {} if payload is None else payload)
    drops = _prepare_pending_drops()
    raw = ""
    with _lock:
        for attempt in range(2):
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                for gen, drop_line in drops:
                    if gen == _daemon_generation:
                        proc.stdin.write(drop_line + "\n")
                        proc.stdin.flush()
                        proc.stdout.readline()
                drops = []
                proc.stdin.write(line + "\n")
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
                raise RuntimeError(f"tofu-model-routing-cli exited while executing op={op}")
            break
    if not raw:
        raise RuntimeError(f"tofu-model-routing-cli failed for op={op}")
    resp = json.loads(raw)
    if not resp.get("ok"):
        _raise_rpc_error(op, resp)
    return resp.get("result")


_COLLECTION_ID_KEYS: dict[str, tuple[str, ...]] = {
    "creators": ("creator_id",),
    "models": ("creator_id", "model_id"),
    "providers": ("provider_id",),
    "provider_accesses": ("provider_access_id",),
    "connections": ("connection_id",),
    "credentials": ("credential_id",),
    "offerings": ("offering_id",),
    "deployments": ("deployment_id",),
}


def sync_document_in_place(target: dict[str, Any], updated: dict[str, Any]) -> None:
    """Update a routing document dict in place while preserving nested row identities."""
    for key in list(target.keys()):
        if key not in updated:
            del target[key]
    for key, new_val in updated.items():
        id_keys = _COLLECTION_ID_KEYS.get(key)
        old_val = target.get(key)
        if id_keys is not None and isinstance(old_val, list) and isinstance(new_val, list):
            by_id = {
                tuple(row[k] for k in id_keys): row
                for row in old_val
                if isinstance(row, dict) and all(k in row for k in id_keys)
            }
            merged: list[Any] = []
            for row in new_val:
                if isinstance(row, dict) and all(k in row for k in id_keys):
                    existing = by_id.pop(tuple(row[k] for k in id_keys), None)
                    if existing is not None:
                        existing.clear()
                        existing.update(row)
                        merged.append(existing)
                        continue
                merged.append(row)
            old_val[:] = merged
        else:
            target[key] = new_val


bridge = sys.modules[__name__]
