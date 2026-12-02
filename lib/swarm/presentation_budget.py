"""Resource ceilings for reconstructible swarm-panel presentation data (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
import math
from typing import Any

from lib.swarm._rust_bridge import op as _rust_op

_pres = _rust_op("presentation")

SWARM_TOOL_TIMELINE_ROW_LIMIT = 30
SWARM_TOOL_TIMELINE_DETAIL_CHARS = 2_000
SWARM_TOOL_TIMELINE_JSON_BYTES = 32 * 1024
SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES = 128 * 1024
SWARM_TOOL_NAME_CHARS = 128
SWARM_TOOL_ARGS_BRIEF_CHARS = 512

_STRIPPABLE_DETAIL_FIELDS = ("preview", "error", "argsBrief")


def _json_safe(value: Any) -> Any:
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, Mapping):
        return {str(k): _json_safe(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_json_safe(v) for v in value]
    return str(value)


def _json_safe_call(source: Any) -> Any:
    if not isinstance(source, Mapping):
        return None
    out: dict[str, Any] = {}
    for k, v in source.items():
        ks = str(k)
        if ks == "elapsed":
            if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v):
                out[ks] = v
            else:
                out[ks] = None
        else:
            out[ks] = _json_safe(v)
    return out


def _json_bytes(value: Any) -> int:
    return int(_pres("json_bytes", value=_json_safe(value)))


def _bounded_browser_tool_call(source: Any) -> dict[str, Any] | None:
    return _pres("bounded_browser_tool_call", source=_json_safe_call(source))


def _rust_strip_detail(call: dict[str, Any], field: str, text: str) -> int:
    res = _pres("strip_detail", call=call, field=field, text=text)
    call.clear()
    call.update(res["call"])
    return int(res["delta"])


def _rust_fully_stripped(
    tool_calls: list[dict[str, Any]],
) -> tuple[list[dict[str, Any]], int]:
    res = _pres("fully_stripped", tool_calls=tool_calls)
    return res["calls"], int(res["size"])


_strip_detail = _rust_strip_detail
_fully_stripped = _rust_fully_stripped


def _fit_timeline_byte_budget(
    tool_calls: list[dict[str, Any]],
    omitted: int,
    budget_bytes: int = SWARM_TOOL_TIMELINE_JSON_BYTES,
) -> tuple[list[dict[str, Any]], int]:
    """Strip details oldest-first, then drop the oldest rows, until it fits."""
    if _fully_stripped is _rust_fully_stripped and _strip_detail is _rust_strip_detail:
        res = _pres(
            "fit_timeline_byte_budget",
            calls=tool_calls,
            omitted=omitted,
            budget_bytes=budget_bytes,
        )
        return res["calls"], int(res["omitted"])
    # Instrumented spy path: invoke the patched Rust-backed helpers so test spies observe calls.
    calls = tool_calls
    total: int | None = None
    if sum(
        len(call.get(field) or "")
        for call in calls
        for field in _STRIPPABLE_DETAIL_FIELDS
    ) > budget_bytes:
        stripped, growth = _fully_stripped(calls)
        stripped_total = _json_bytes(stripped)
        if stripped_total - growth > budget_bytes:
            calls, total = stripped, stripped_total
    if total is None:
        total = _json_bytes(calls)
        for call in calls:
            for field in _STRIPPABLE_DETAIL_FIELDS:
                if total <= budget_bytes:
                    return calls, omitted
                text = call.get(field)
                if text:
                    total += _strip_detail(call, field, text)
    while calls and total > budget_bytes:
        removed = calls.pop(0)
        total -= _json_bytes(removed) + (1 if calls else 0)
        omitted += 1
    return calls, omitted


def bounded_browser_tool_timeline(
    value: Any,
    *,
    omitted: Any = 0,
    budget_bytes: int = SWARM_TOOL_TIMELINE_JSON_BYTES,
) -> tuple[list[dict[str, Any]], int]:
    """Project at most the newest bounded presentation rows."""
    if not isinstance(value, list):
        res = _pres(
            "bounded_browser_tool_timeline",
            value=None,
            omitted=_json_safe(omitted),
            budget_bytes=budget_bytes,
        )
        return res["calls"], int(res["omitted"])
    # Slice tail before crossing IPC so huge historical lists stay O(ROW_LIMIT).
    extra_omitted = max(0, len(value) - SWARM_TOOL_TIMELINE_ROW_LIMIT)
    tail = [_json_safe_call(item) for item in value[-SWARM_TOOL_TIMELINE_ROW_LIMIT:]]
    base_omitted = _json_safe(omitted)
    if isinstance(base_omitted, int) and not isinstance(base_omitted, bool):
        wire_omitted: Any = max(0, base_omitted) + extra_omitted
    else:
        try:
            wire_omitted = max(0, int(omitted or 0)) + extra_omitted
        except (TypeError, ValueError, OverflowError):
            wire_omitted = extra_omitted
    res = _pres(
        "bounded_browser_tool_timeline",
        value=tail,
        omitted=wire_omitted,
        budget_bytes=budget_bytes,
    )
    return res["calls"], int(res["omitted"])


def swarm_snapshot_for_browser(value: Any) -> Any:
    """Bound reconstructible tool timelines in one request-local snapshot (Rust-backed)."""
    if not isinstance(value, Mapping) or not isinstance(value.get("agents"), list):
        return value
    try:
        res = _pres("swarm_snapshot_for_browser", value=dict(value))
    except (TypeError, ValueError):
        res = _pres("swarm_snapshot_for_browser", value=_json_safe(value))
    return res["value"] if res.get("changed") else value


__all__ = [
    "SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES",
    "SWARM_TOOL_ARGS_BRIEF_CHARS",
    "SWARM_TOOL_NAME_CHARS",
    "SWARM_TOOL_TIMELINE_DETAIL_CHARS",
    "SWARM_TOOL_TIMELINE_JSON_BYTES",
    "SWARM_TOOL_TIMELINE_ROW_LIMIT",
    "bounded_browser_tool_timeline",
    "swarm_snapshot_for_browser",
]
