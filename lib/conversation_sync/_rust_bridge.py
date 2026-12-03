"""Persistent JSON-lines bridge to the pure-Rust `tofu-conversation-sync-cli`."""

from __future__ import annotations

import atexit
from collections.abc import Mapping
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
from itertools import count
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
_REPO_ROOT = _PKG_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / "packages" / "tofu-conversation-sync"
_BIN_NAME = "tofu-conversation-sync-cli.exe" if sys.platform == "win32" else "tofu-conversation-sync-cli"
_I64_MIN, _U64_MAX = -(1 << 63), (1 << 64) - 1

_lock = threading.Lock()
_explicit_bin = _cached_auto_bin = _daemon_bin = ""
_daemon_pid = _daemon_epoch = 0
_daemon_proc: subprocess.Popen | None = None
_req_counter = count(1)

_REQUIRED_NATIVE_EXT_SYMBOLS: tuple[str, ...] = (
    "bind_accepted_capabilities", "decode_cancellation", "decode_cursor",
    "decode_stored_turn_image", "encode_cancellation", "encode_cursor",
    "encode_sequence_hint", "is_conversation_attempt", "is_lineage_value",
    "persisted_result_is_conversation_attempt", "public_conversation_settings",
    "public_execution_fields", "stream_start_cursor", "turn_image_owner_scope",
)


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    try:
        return sources_mtime <= 0.0 or path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


def _rust_sources_mtime() -> float:
    files = [p for p in (_RUST_DIR / "Cargo.toml", _RUST_DIR / "Cargo.lock") if p.is_file()]
    src_dir = _RUST_DIR / "src"
    if src_dir.is_dir():
        files.extend(src_dir.rglob("*.rs"))
    return max((p.stat().st_mtime for p in files), default=0.0)


def _select_native_ext(mod: Any) -> Any:
    if mod is None or not all(hasattr(mod, sym) for sym in _REQUIRED_NATIVE_EXT_SYMBOLS):
        return None
    sources_mtime = _rust_sources_mtime()
    if sources_mtime > 0.0 and shutil.which("cargo") is not None and (ext_file := getattr(mod, "__file__", None)):
        try:
            if Path(ext_file).stat().st_mtime < sources_mtime:
                return None
        except OSError:
            return None
    return mod


try:
    import tofu_conversation_sync as _imported_native_ext
except ImportError:
    _imported_native_ext = None

native_ext = _select_native_ext(_imported_native_ext)


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    return next((str(c) for p in ("release", "debug") if _is_fresh(c := cache_dir / p / _BIN_NAME, sources_mtime)), "")


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ""
        _close_daemon_locked()


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin and _is_fresh(Path(_cached_auto_bin), sources_mtime):
        return _cached_auto_bin
    _cached_auto_bin = ""
    cargo = shutil.which("cargo")
    if not cargo or not (_RUST_DIR / "Cargo.toml").is_file():
        return ""
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode("utf-8")).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f"tofu-conversation-sync-cli-rust-cache-{repo_hash}"
    if fresh := _find_fresh_cached_binary(cache_dir, sources_mtime):
        _cached_auto_bin = fresh
        return fresh
    cache_dir.mkdir(parents=True, exist_ok=True)
    debug_candidate = cache_dir / "debug" / _BIN_NAME
    with (cache_dir / ".tofu-conversation-sync-cli-build.lock").open("a+", encoding="utf-8") as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            if fresh := _find_fresh_cached_binary(cache_dir, sources_mtime):
                _cached_auto_bin = fresh
                return fresh
            proc = subprocess.run(
                [cargo, "build", "--locked", "--offline", "--no-default-features",
                 "--target-dir", str(cache_dir), "--bin", "tofu-conversation-sync-cli"],
                cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            return ""
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f"Explicit tofu-conversation-sync-cli binary is not executable: {_explicit_bin!r}")
    sources_mtime, on_path, bundled = _rust_sources_mtime(), shutil.which("tofu-conversation-sync-cli"), _PKG_DIR / "_bin" / _BIN_NAME
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    for cand in (bundled, _RUST_DIR / "target" / "release" / _BIN_NAME, _RUST_DIR / "target" / "debug" / _BIN_NAME,
                 _REPO_ROOT / "target" / "release" / _BIN_NAME, _REPO_ROOT / "target" / "debug" / _BIN_NAME):
        if _is_fresh(cand, sources_mtime):
            return str(cand)
    if built := _auto_build_cli():
        return built
    if shutil.which("cargo") is None:
        if on_path and _is_exec(Path(on_path)):
            return on_path
        if _is_exec(bundled):
            return str(bundled)
    raise RuntimeError("Rust tofu-conversation-sync-cli binary not found on PATH or in packages/tofu-conversation-sync/target")


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc, _daemon_proc, _daemon_bin, _daemon_pid = _daemon_proc, None, "", 0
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
    global _lock, _daemon_proc, _daemon_bin, _daemon_pid
    _lock, _daemon_proc, _daemon_bin, _daemon_pid = threading.Lock(), None, "", 0


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_epoch
    binary, pid = resolve_cli_bin(), os.getpid()
    if _daemon_proc is not None and _daemon_proc.poll() is None and _daemon_bin == binary and _daemon_pid == pid:
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, "jsonl"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1,
    )
    _daemon_bin, _daemon_pid = binary, pid
    _daemon_epoch += 1
    return _daemon_proc


def daemon_epoch() -> int:
    with _lock:
        _ensure_daemon_locked()
        return _daemon_epoch


def call(op: str, payload: dict[str, Any]) -> Any:
    """Execute one Rust `tofu-conversation-sync-cli jsonl` RPC operation."""
    line = json.dumps({"id": next(_req_counter), "op": op, "payload": payload}, ensure_ascii=False)
    line.encode("utf-8")
    raw = ""
    with _lock:
        for attempt in range(2):
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(line + "\n")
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
                raise RuntimeError(f"tofu-conversation-sync-cli exited while executing op={op}")
        else:
            raise RuntimeError(f"tofu-conversation-sync-cli failed for op={op}")
    resp = json.loads(raw)
    if not resp.get("ok"):
        raise ValueError(resp.get("error") or f"Rust op {op} failed")
    return resp.get("result")


def op(name: str):
    return lambda action, **kwargs: call(name, {"action": action, **kwargs})


def _enc_int(iv: int) -> Any:
    return iv if _I64_MIN <= iv <= _U64_MAX else {"$__tofu_int__": str(iv)}


def _enc_float(fv: float) -> Any:
    return fv if math.isfinite(fv) else {"$__tofu_nonfinite__": "nan" if math.isnan(fv) else ("inf" if fv > 0 else "-inf")}


def encode_for_validation(value: Any, _seen: set[int] | None = None) -> Any:
    """Losslessly tag non-JSON Python values for Rust schema validation."""
    kind = type(value)
    if value is None or kind is bool or kind is str:
        return value
    if kind is int:
        return _enc_int(value)
    if kind is float:
        return _enc_float(value)
    if kind is dict:
        return {k: encode_for_validation(v) for k, v in value.items()} if all(type(k) is str for k in value) else {"$__tofu_nonjson__": "dict_non_str_keys"}
    if kind is list:
        return [encode_for_validation(item) for item in value]
    if isinstance(value, bool):
        return bool(value)
    if isinstance(value, int):
        return _enc_int(int(value))
    if isinstance(value, float):
        return _enc_float(float(value))
    if isinstance(value, str):
        return str(value)
    if isinstance(value, list):
        return [encode_for_validation(item) for item in value]
    if isinstance(value, Mapping):
        seen, ident = set() if _seen is None else _seen, id(value)
        if ident in seen:
            return {"$__tofu_nonjson__": "cycle"}
        seen.add(ident)
        try:
            return {str(k): encode_for_validation(v, seen) for k, v in value.items()} if all(isinstance(k, str) for k in value) else {"$__tofu_nonjson__": "mapping_non_str_keys"}
        finally:
            seen.discard(ident)
    return {"$__tofu_nonjson__": kind.__name__}


def pick(mapping: Mapping[str, Any], *keys: str) -> dict[str, Any]:
    return {k: encode_for_validation(mapping[k]) for k in keys if k in mapping}


def filter_mapping_keys(
    mapping: Mapping[Any, Any], *, op: str, action: str,
    payload_key: str, excluded_key: str, excluded: list[str], extra: Mapping[str, Any] | None = None,
) -> dict[Any, Any]:
    base = dict(extra) if extra else {}
    if all(type(k) is str for k in mapping):
        try:
            return dict(call(op, {**base, "action": action, payload_key: dict(mapping), excluded_key: excluded}))
        except (TypeError, ValueError):
            pass
    kept = set(call(op, {**base, "action": action, payload_key: {k: True for k in mapping if isinstance(k, str)}, excluded_key: excluded}))
    return {k: v for k, v in mapping.items() if not isinstance(k, str) or k in kept}
