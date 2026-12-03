"""Undo capability for canonical file changes, backed by Rust."""

from lib.conversation_sync import _rust_bridge as _rb

try:
    import tofu_turn_lifecycle as _native
except ImportError:
    _native = None


def local_undo_available(files, *, truncated=False):
    if _native is not None:
        return _native.local_undo_available(files, bool(truncated))
    return bool(_rb.call("command_policy", {
        "action": "local_undo_available",
        "files": _rb.encode_for_validation(files),
        "truncated": bool(truncated),
    }))
