"""Compare ordered final request history at a common provider boundary (Rust-backed)."""

from collections.abc import Mapping
from dataclasses import dataclass, field

from lib.llm._rust_bridge import call as _rust_call


def request_history_field(protocol: str) -> str:
    """Select the ordered item array emitted by the wire protocol."""
    from lib.llm.request import require_wire_protocol

    return 'input' if require_wire_protocol(protocol) == 'responses' else 'messages'


@dataclass(frozen=True)
class RequestPrefixComparison:
    """A local verdict and the suffix after an unchanged previous request."""

    full_reason: str = ''
    suffix: list = field(default_factory=list, repr=False, compare=False)


def compare_request_prefix(
        previous: Mapping | None,
        current: Mapping,
        *,
        protocol: str,
        variable_fields: frozenset[str] = frozenset(),
) -> RequestPrefixComparison:
    """Compare request fields and ordered input by ordered decoded values."""
    if previous is None:
        return RequestPrefixComparison('no_checkpoint')
    history_field = request_history_field(protocol)
    res = _rust_call("wire_compare_request_prefix", {
        "previous": previous,
        "current": current,
        "history_field": history_field,
        "variable_fields": list(variable_fields),
    })
    return RequestPrefixComparison(
        full_reason=res.get("full_reason", ""),
        suffix=res.get("suffix", []),
    )
