"""Derived Responses replay-order witnesses; no execution or storage authority (Rust-backed)."""

from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.llm.responses_state_origin import STATE_ORIGIN_TYPE

REPLAY_ORDER_TYPE = 'tofu_replay_order'
CUSTOM_CALLS_TYPE = 'tofu_custom_call_projection'
MAX_REPLAY_ORDER_ENTRIES = 4096
MAX_REPLAY_MESSAGE_TEXT_BYTES = 256 * 1024


class ReplayOrderError(ValueError):
    """Fixed-code failure; caller/native payload never enters diagnostics."""

    def __init__(self, code='native_replay_projection_mismatch'):
        self.code = code
        super().__init__(code)


def _call_replay(op, payload, *, strict_json=False):
    try:
        return _rust_call(op, payload, strict_json=strict_json)
    except RustRpcError as exc:
        raise ReplayOrderError(exc.code or 'native_replay_projection_mismatch') from None
    except (TypeError, ValueError, RecursionError, UnicodeError):
        raise ReplayOrderError() from None


def custom_arguments(raw):
    """Represent a Responses freeform string in the canonical JSON-object IR."""
    return _rust_call("replay_custom_arguments", {"raw": raw})


def _digest(value):
    return _call_replay("replay_canonical_digest", {"value": value}, strict_json=True)


def capture_custom_calls(output, message, *, tool_name_reverse=None):
    """Bind only occurrence indices to canonical calls, never retain executable input."""
    return _rust_call("replay_capture_custom_calls", {
        "output": list(output or ()),
        "message": message if isinstance(message, dict) else {},
        "reverse": dict(tool_name_reverse or {}),
    })


def custom_call_indices(message):
    """Validate the occurrence witness against the current canonical calls."""
    if not isinstance(message, dict):
        return frozenset()
    indices = _call_replay("replay_custom_call_indices", {"message": message})
    return frozenset(indices)


def capture_replay_order(output, message, native_items, *, tool_name_reverse=None):
    """Retain an order witness only when native state meets prose or calls."""
    return _rust_call("replay_capture_order", {
        "output": list(output or ()),
        "message": message if isinstance(message, dict) else {},
        "native_items": list(native_items or ()),
        "reverse": dict(tool_name_reverse or {}),
        "max_entries": int(MAX_REPLAY_ORDER_ENTRIES),
        "max_text_bytes": int(MAX_REPLAY_MESSAGE_TEXT_BYTES),
    })


def ordered_replay(message, function_calls, *, allowed_types,
                   omit_unencrypted_reasoning=False):
    """Return proven order, or None for historical sidecars without a witness."""
    res = _call_replay("replay_ordered", {
        "message": message if isinstance(message, dict) else {},
        "function_calls": list(function_calls or ()),
        "allowed_types": sorted(allowed_types),
        "omit_unencrypted_reasoning": bool(omit_unencrypted_reasoning),
        "max_entries": int(MAX_REPLAY_ORDER_ENTRIES),
    }, strict_json=True)
    return res["items"] if res.get("matched") else None


def _sync_retired_messages(messages, updated_messages):
    for orig, upd in zip(messages, updated_messages):
        if not isinstance(orig, dict) or not isinstance(upd, dict):
            continue
        if '_responses_items' in upd:
            if orig.get('_responses_items') != upd['_responses_items']:
                orig['_responses_items'] = upd['_responses_items']
        elif '_responses_items' in orig:
            orig.pop('_responses_items', None)


def retire_foreign_lineage_state(messages, lineage: str) -> int:
    """Retire reasoning whose ciphertext belongs to another affinity lineage."""
    if not messages or not lineage:
        return 0
    msg_list = list(messages)
    res = _rust_call("replay_retire_foreign_lineage_state", {
        "messages": msg_list,
        "lineage": str(lineage),
    })
    count = int(res.get("count", 0))
    if count:
        _sync_retired_messages(msg_list, res["messages"])
    return count


def retire_rejected_reasoning_state(messages) -> int:
    """Drop encrypted ``reasoning`` items a provider refused to decrypt."""
    if not messages:
        return 0
    msg_list = list(messages)
    res = _rust_call("replay_retire_rejected_reasoning_state", {"messages": msg_list})
    count = int(res.get("count", 0))
    if count:
        _sync_retired_messages(msg_list, res["messages"])
    return count
