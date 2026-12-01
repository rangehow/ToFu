"""Persistent JSON-lines bridge to the pure-Rust `tofu-conversation-sync-cli`.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)`.
  2. `tofu-conversation-sync-cli` on `PATH` (`shutil.which`).
  3. Repo/package build outputs (`packages/tofu-conversation-sync/target/{release,debug}/`,
     and sibling `_bin/`).
  4. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-conversation-sync-cli`
     into a cached temp target directory when `cargo` and `Cargo.toml` exist.

Fails closed with `RuntimeError` if no Rust binary is available; there is no
pure-Python fallback engine.
"""

from __future__ import annotations

import atexit
from collections.abc import Mapping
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
_BIN_NAME = (
    "tofu-conversation-sync-cli.exe"
    if sys.platform == "win32"
    else "tofu-conversation-sync-cli"
)

_I64_MIN = -(1 << 63)
_U64_MAX = (1 << 64) - 1

_lock = threading.Lock()
_explicit_bin: str = ""
_cached_auto_bin: str = ""
_daemon_bin: str = ""
_daemon_proc: subprocess.Popen | None = None
_daemon_epoch = 0
_next_req_id = 0

try:
    import tofu_conversation_sync as native_ext
except ImportError:
    native_ext = None


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-conversation-sync-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ""
        _close_daemon_locked()


def _auto_build_cli() -> str:
    global _cached_auto_bin
    if _cached_auto_bin and _is_exec(Path(_cached_auto_bin)):
        return _cached_auto_bin
    cargo = shutil.which("cargo")
    if not cargo or not (_RUST_DIR / "Cargo.toml").is_file():
        return ""
    cache_dir = Path(tempfile.gettempdir()) / "tofu-conversation-sync-cli-rust-cache"
    candidate = cache_dir / "release" / _BIN_NAME
    if _is_exec(candidate):
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    debug_candidate = cache_dir / "debug" / _BIN_NAME
    if _is_exec(debug_candidate):
        _cached_auto_bin = str(debug_candidate)
        return _cached_auto_bin
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(cache_dir)
    proc = subprocess.run(
        [
            cargo, "build", "--locked", "--offline", "--no-default-features",
            "--bin", "tofu-conversation-sync-cli",
        ],
        cwd=str(_RUST_DIR),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0 and _is_exec(debug_candidate):
        _cached_auto_bin = str(debug_candidate)
        return _cached_auto_bin
    return ""


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-conversation-sync-cli` executable path."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f"Explicit tofu-conversation-sync-cli binary is not executable: {_explicit_bin!r}"
        )
    on_path = shutil.which("tofu-conversation-sync-cli")
    if on_path and _is_exec(Path(on_path)):
        return on_path
    for candidate in (
        _PKG_DIR / "_bin" / _BIN_NAME,
        _RUST_DIR / "target" / "release" / _BIN_NAME,
        _RUST_DIR / "target" / "debug" / _BIN_NAME,
    ):
        if _is_exec(candidate):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError(
        "Rust tofu-conversation-sync-cli binary not found on PATH or in "
        "packages/tofu-conversation-sync/target"
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin
    proc = _daemon_proc
    _daemon_proc = None
    _daemon_bin = ""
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


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_epoch
    binary = resolve_cli_bin()
    if (
        _daemon_proc is not None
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
    _daemon_epoch += 1
    return _daemon_proc


def daemon_epoch() -> int:
    with _lock:
        _ensure_daemon_locked()
        return _daemon_epoch


def call(op: str, payload: dict[str, Any]) -> Any:
    """Execute one Rust `tofu-conversation-sync-cli jsonl` RPC operation."""
    global _next_req_id
    with _lock:
        _next_req_id += 1
        req_id = _next_req_id
        line = json.dumps({"id": req_id, "op": op, "payload": payload}, ensure_ascii=False)
        line.encode("utf-8")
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
            if not raw:
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise RuntimeError(f"tofu-conversation-sync-cli exited while executing op={op}")
            resp = json.loads(raw)
            if not resp.get("ok"):
                raise ValueError(resp.get("error") or f"Rust op {op} failed")
            return resp.get("result")
    raise RuntimeError(f"tofu-conversation-sync-cli failed for op={op}")


def op(name: str):
    """Return a bound `fn(action, **kwargs)` dispatcher for Rust operation `name`."""
    return lambda action, **kwargs: call(name, {"action": action, **kwargs})


def encode_for_validation(value: Any, _seen: set[int] | None = None) -> Any:
    """Losslessly tag non-JSON Python values for Rust schema validation."""
    kind = type(value)
    if value is None or kind is bool or kind is str:
        return value
    if kind is int:
        return value if _I64_MIN <= value <= _U64_MAX else {"$__tofu_int__": str(value)}
    if kind is float:
        if math.isfinite(value):
            return value
        return {
            "$__tofu_nonfinite__": (
                "nan" if math.isnan(value) else ("inf" if value > 0 else "-inf")
            )
        }
    if kind is dict:
        if all(type(k) is str for k in value):
            return {k: encode_for_validation(v) for k, v in value.items()}
        return {"$__tofu_nonjson__": "dict_non_str_keys"}
    if kind is list:
        return [encode_for_validation(item) for item in value]
    if isinstance(value, bool):
        return bool(value)
    if isinstance(value, int):
        iv = int(value)
        return iv if _I64_MIN <= iv <= _U64_MAX else {"$__tofu_int__": str(iv)}
    if isinstance(value, float):
        fv = float(value)
        if math.isfinite(fv):
            return fv
        return {
            "$__tofu_nonfinite__": (
                "nan" if math.isnan(fv) else ("inf" if fv > 0 else "-inf")
            )
        }
    if isinstance(value, str):
        return str(value)
    if isinstance(value, list):
        return [encode_for_validation(item) for item in value]
    if isinstance(value, Mapping):
        if _seen is None:
            _seen = set()
        ident = id(value)
        if ident in _seen:
            return {"$__tofu_nonjson__": "cycle"}
        _seen.add(ident)
        try:
            if all(isinstance(k, str) for k in value):
                return {str(k): encode_for_validation(v, _seen) for k, v in value.items()}
            return {"$__tofu_nonjson__": "mapping_non_str_keys"}
        finally:
            _seen.discard(ident)
    return {"$__tofu_nonjson__": kind.__name__}


def filter_mapping_keys(
    mapping: Mapping[Any, Any],
    *,
    op: str,
    action: str,
    payload_key: str,
    excluded_key: str,
    excluded: list[str],
    extra: Mapping[str, Any] | None = None,
) -> dict[Any, Any]:
    """Filter a mapping via Rust, preserving any non-JSON Python values/keys."""
    base = dict(extra) if extra else {}
    if all(type(k) is str for k in mapping):
        try:
            return dict(call(op, {
                **base,
                "action": action,
                payload_key: dict(mapping),
                excluded_key: excluded,
            }))
        except (TypeError, ValueError):
            pass
    str_probe = {k: True for k in mapping if isinstance(k, str)}
    kept = set(call(op, {
        **base,
        "action": action,
        payload_key: str_probe,
        excluded_key: excluded,
    }))
    return {k: v for k, v in mapping.items() if not isinstance(k, str) or k in kept}
