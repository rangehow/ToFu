"""Readable Responses reasoning reconciliation; opaque replay stays in _sse (Rust-backed)."""
from __future__ import annotations

from lib.llm._rust_bridge import (
    RustRpcError,
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)


class ReasoningSummaryError(ValueError):
    """A malformed, conflicting or unrepresentable readable reasoning stream."""


class ReasoningSummaryReconciler:
    """Per-attempt readable state with explicit identity and bounded storage."""

    def __init__(self, *, max_output_index: int, max_item_id_chars: int):
        res = _rust_call("responses_reasoning_new", {
            "max_output_index": int(max_output_index),
            "max_item_id_chars": int(max_item_id_chars),
        })
        self._handle: int = int(res["handle"])
        self._gen: int = _daemon_generation()

    def __del__(self) -> None:
        handle = getattr(self, "_handle", 0)
        if handle:
            _queue_drop("responses_reasoning_drop", handle, getattr(self, "_gen", 0))
            self._handle = 0

    def _call(self, op: str, payload: dict) -> list[str]:
        try:
            return _rust_call(op, payload, strict_json=True)
        except RustRpcError as exc:
            raise ReasoningSummaryError(str(exc)) from None
        except UnicodeEncodeError as exc:
            raise ReasoningSummaryError('reasoning text must be valid UTF-8') from exc
        except (TypeError, ValueError) as exc:
            raise ReasoningSummaryError(str(exc)) from exc

    def event(self, event: dict) -> list[str]:
        """Consume readable text deltas/done and summary-part lifecycle events."""
        return self._call("responses_reasoning_event", {
            "handle": self._handle,
            "event": event,
        })

    def item(self, item: dict, output_index: object, *, added: bool = False) -> list[str]:
        """Reconcile one reasoning output item; metadata never erases text."""
        return self._call("responses_reasoning_item", {
            "handle": self._handle,
            "item": item,
            "output_index": output_index,
            "added": bool(added),
        })

    def terminal(self, output: list[dict]) -> list[str]:
        """Validate all final reasoning snapshots before returning any text."""
        return self._call("responses_reasoning_terminal", {
            "handle": self._handle,
            "output": list(output),
        })
