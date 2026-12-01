"""Conversation cancellation attribution on the existing durable control port.

Routed directly to the pure-Rust `tofu-conversation-sync` engine.
"""

from __future__ import annotations

from lib.conversation_sync import _rust_bridge as _rb
from lib.durable_worker import WorkerProtocolError

_CONTRACT = "tofu.conversation-cancel/v1"


def encode_cancellation(reason: str = "", detail: str = "") -> str:
    if not isinstance(reason, str) or not isinstance(detail, str):
        raise TypeError("conversation cancellation cause must be text")
    if _rb.native_ext is not None:
        return _rb.native_ext.encode_cancellation(reason, detail)
    return _rb.call("worker_control", {
        "action": "encode_cancellation",
        "reason": reason,
        "detail": detail,
    })


def decode_cancellation(value: str) -> tuple[str, str]:
    if not isinstance(value, str):
        raise WorkerProtocolError("conversation cancellation cause must be text")
    try:
        if _rb.native_ext is not None:
            reason, detail = _rb.native_ext.decode_cancellation(value)
        else:
            reason, detail = _rb.call("worker_control", {
                "action": "decode_cancellation",
                "value": value,
            })
    except ValueError as error:
        raise WorkerProtocolError(
            "invalid conversation cancellation envelope"
        ) from error
    return reason, detail
