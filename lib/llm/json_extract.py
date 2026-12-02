"""Shared LLM-reply JSON extraction backed by pure-Rust `tofu-llm`."""

from __future__ import annotations

from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


def extract_first_json_object(content, *, log_prefix='[LLM]', log=None):
    """Extract the first JSON object from an LLM reply (tolerates code fences)."""
    if not content:
        return None
    try:
        res = _rust_call("json_extract_first_object", {"content": str(content)})
    except RustRpcError as e:
        (log or logger).warning('%s LLM reply was not parseable JSON: %s', log_prefix, e)
        return None
    return res["value"] if res.get("found") else None
