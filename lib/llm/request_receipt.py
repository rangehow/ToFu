"""Secret-free wire parameter receipts shared by model transport adapters (Rust-backed)."""
from collections.abc import Mapping

from lib.llm._rust_bridge import call as _rust_call

_RECEIPT_CONTROL_KEYS = (
    "max_tokens", "max_completion_tokens", "temperature", "top_p",
    "reasoning", "reasoning_effort", "effort", "output_config", "thinking",
)


def request_parameter_receipt(request: Mapping) -> dict:
    # Read ONLY scalar control keys via Mapping.get so sealed AdmittedRequest
    # wrappers never decode their prompt payload bytes.
    controls = {}
    for key in _RECEIPT_CONTROL_KEYS:
        value = request.get(key)
        if value is not None:
            controls[key] = value
    return _rust_call("wire_request_parameter_receipt", {"request": controls})
