"""Conversation cancellation attribution on the existing durable control port."""

from __future__ import annotations

from lib.conversation_sync import _rust_bridge as _rb
from lib.durable_worker import WorkerProtocolError

_CONTRACT, _wc = "tofu.conversation-cancel/v1", _rb.op("worker_control")


def encode_cancellation(reason: str = "", detail: str = "") -> str:
    if not isinstance(reason, str) or not isinstance(detail, str):
        raise TypeError("conversation cancellation cause must be text")
    return _rb.native_ext.encode_cancellation(reason, detail) if _rb.native_ext is not None else _wc("encode_cancellation", reason=reason, detail=detail)


def decode_cancellation(value: str) -> tuple[str, str]:
    if not isinstance(value, str):
        raise WorkerProtocolError("conversation cancellation cause must be text")
    try:
        reason, detail = _rb.native_ext.decode_cancellation(value) if _rb.native_ext is not None else _wc("decode_cancellation", value=value)
    except ValueError as error:
        raise WorkerProtocolError("invalid conversation cancellation envelope") from error
    return reason, detail
