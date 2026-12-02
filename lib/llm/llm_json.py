"""lib/llm/llm_json.py — Shared helpers for parsing JSON out of LLM output.

Delegates fence stripping, balanced-block extraction, and truncated-JSON
salvage to pure-Rust `tofu-llm`.
"""

from __future__ import annotations

from typing import Any

from lib.llm._rust_bridge import call as _rust_call


def strip_code_fences(text: str | None) -> str:
    """Strip a single leading/trailing markdown code fence."""
    return _rust_call("json_strip_code_fences", {"text": text or ""})


def _first_balanced_block(s: str) -> Any | None:
    res = _rust_call("json_first_balanced_block", {"text": s or ""})
    return res["value"] if res.get("found") else None


def _repair_truncated_json(s: str) -> Any | None:
    res = _rust_call("json_repair_truncated", {"text": s or ""})
    return res["value"] if res.get("found") else None


def extract_json(text: str | None, *, repair: bool = False) -> Any | None:
    """Parse the first JSON value out of (possibly messy) LLM output."""
    if not text:
        return None
    res = _rust_call("json_extract", {"text": text, "repair": bool(repair)})
    return res["value"] if res.get("found") else None


__all__ = ['strip_code_fences', 'extract_json']
