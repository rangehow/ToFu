"""Reuse the compiled JavaScript reactor across processes.

Entry point: load_compiled_module. Compiling the pinned reactor takes over a
second on one core, while deserializing the same engine artifact takes
milliseconds. The file is derived data under ``data_root()``: a missing,
unreadable, foreign, corrupted or incompatible artifact is only a cache miss,
and compilation produces the identical module. Pure-Rust
``tofu_tools::javascript_cache`` owns the private-file trust check and atomic
publish; Wasmtime itself rejects an artifact built for another version, target
or engine configuration.
Dependencies: Wasmtime (passed by the caller) and lib.runtime.runtime_paths.
"""
from __future__ import annotations

import base64
import os

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

_PREFIX = 'quickjs-'
_SUFFIX = '.cwasm'


def compiled_module_path(wasm_sha256: str) -> str:
    from lib.runtime.runtime_paths import data_root
    return os.path.join(data_root(), 'javascript-engine',
                        f'{_PREFIX}{wasm_sha256[:16]}{_SUFFIX}')


def _read_owned_payload(path: str) -> bytes | None:
    loaded = _bridge.call(
        'javascript_cache_load',
        {
            'path': path,
            'owner_uid': os.getuid() if hasattr(os, 'getuid') else None,
        },
    )
    if not isinstance(loaded, dict) or not loaded.get('payload_b64'):
        return None
    return base64.b64decode(loaded['payload_b64'])


def _write_payload(path: str, payload: bytes) -> None:
    _bridge.call(
        'javascript_cache_store',
        {
            'path': path,
            'payload_b64': base64.b64encode(payload).decode('ascii'),
        },
        strict=True,
    )


def load_compiled_module(wasmtime, engine, wasm: bytes, wasm_sha256: str):
    """Return the reactor module for *engine*, compiling only on a cache miss."""
    path = compiled_module_path(wasm_sha256)
    try:
        payload = _read_owned_payload(path)
        if payload is not None:
            return wasmtime.Module.deserialize(engine, payload)
    except Exception as exc:  # noqa: BLE001 -- any unusable artifact is a miss
        logger.info('[JavaScript] compiled engine cache ignored: %s', exc)
    module = wasmtime.Module(engine, wasm)
    try:
        _write_payload(path, bytes(module.serialize()))
    except Exception as exc:  # noqa: BLE001 -- the compiled module is already usable
        logger.info('[JavaScript] compiled engine cache not written: %s', exc)
    return module
