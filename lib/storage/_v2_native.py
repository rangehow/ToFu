"""Load the one Rust storage.v2 client extension.

``packages/tofu-storage-client`` is the client; this module only resolves the
compiled ``tofu_storage_client`` extension for ``lib/storage/v2_client.py``.
There is deliberately no Python transport fallback: a process without the
extension refuses to construct a native storage client instead of silently
running a second client implementation.

Build/install it with the shared native-extension owner::

    python3 scripts/build_native_extensions.py \
        --build --crates tofu-storage-client --out-dir build/native-extensions
    python3 scripts/build_native_extensions.py \
        --install-into .venv/lib/python3.12/site-packages \
        --ext-dir build/native-extensions --crates tofu-storage-client
"""

from __future__ import annotations

from types import ModuleType

_NATIVE: ModuleType | None = None


def load_native_client() -> ModuleType:
    """Return the compiled extension, or refuse with the build command."""
    global _NATIVE
    if _NATIVE is not None:
        return _NATIVE
    try:
        import tofu_storage_client as native
    except ImportError as error:
        raise RuntimeError(
            'the native storage.v2 client extension (tofu_storage_client) is '
            'not installed; build it with scripts/build_native_extensions.py '
            '--build --crates tofu-storage-client'
        ) from error
    for symbol in ('StorageV2Client', 'Cancellation', 'StorageClientError'):
        if not hasattr(native, symbol):
            raise RuntimeError(
                f'tofu_storage_client is missing {symbol}; rebuild the native '
                'storage.v2 client extension')
    _NATIVE = native
    return native


def reset_native_client_for_tests() -> None:
    """Drop the cached module so a test can re-probe the environment."""
    global _NATIVE
    _NATIVE = None


__all__ = ['load_native_client', 'reset_native_client_for_tests']
