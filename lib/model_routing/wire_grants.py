"""Wire-level credential grant semantics shared by routing and probe apply.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

__all__ = [
    "grant_exclusions_by_model",
    "grant_allows_wire",
    "grant_for",
    "grant_key",
]


def grant_key(ref: Mapping[str, Any]) -> tuple[str, str]:
    pair = _rust_call("grant_key", {"reference": dict(ref)})
    return (pair[0], pair[1])


def grant_for(
    grants: Sequence[Mapping[str, Any]],
    ref: Mapping[str, Any],
) -> Mapping[str, Any] | None:
    idx = _rust_call(
        "grant_for_index",
        {"grants": [dict(g) for g in grants], "reference": dict(ref)},
    )
    return None if idx is None else grants[idx]


def grant_allows_wire(
    grant: Mapping[str, Any] | None,
    wire_model_id: str,
) -> bool:
    return bool(
        _rust_call(
            "grant_allows_wire",
            {
                "grant": None if grant is None else dict(grant),
                "wire_model_id": wire_model_id,
            },
        )
    )


def grant_exclusions_by_model(
    credentials: Sequence[Mapping[str, Any]],
) -> dict[tuple[str, str], set[str]]:
    rows = _rust_call(
        "grant_exclusions_by_model",
        {"credentials": [dict(c) for c in credentials]},
    )
    return {(pair[0], pair[1]): set(wires) for pair, wires in rows}
