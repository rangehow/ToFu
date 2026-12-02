"""Occurrence-local, untrusted tool observations for L2 summary input only (Rust-backed)."""

from __future__ import annotations

import json
import re

from lib.tasks_pkg.compaction import _rust_bridge

_TOOL_EVIDENCE_MAX_BYTES = 4096
_TOOL_EVIDENCE_PREVIEW_BYTES = 1600
EVIDENCE_PARSE_CHARS = 32768
EVIDENCE_MAX_BLOCKS = 16
_IDENTITY_CHARS = 512
_MARKER = "\n...[tool evidence middle omitted]...\n"
_OPAQUE = re.compile(r'data:[^\s"<>]+|[A-Za-z0-9+/=_-]{80,}', re.I)
_SENSITIVE = re.compile(r"base64|ciphertext|encrypted_content|image_url|data:image", re.I)
_FIELDS = (
    "artifactRef", "artifactId", "resultId", "status", "executionStatus",
    "sourceCoverage", "viewCoverage", "retentionCoverage", "truncated",
    "isError", "exit_code",
)


def _guard_value(v, *, is_identity: bool = False):
    if isinstance(v, str):
        if is_identity:
            if len(v) > _IDENTITY_CHARS:
                return "x" * (_IDENTITY_CHARS + 1)
            return str(v) if type(v) is not str else v
        if len(v) > EVIDENCE_PARSE_CHARS:
            half = _TOOL_EVIDENCE_PREVIEW_BYTES // 2
            return str(v[:half]) + _MARKER + str(v[-half:])
        return str(v) if type(v) is not str else v
    if isinstance(v, int) and not isinstance(v, bool) and v.bit_length() > 64:
        return {"_oversizedInt": True}
    if isinstance(v, dict):
        return {str(k): _guard_value(val) for k, val in v.items()}
    if isinstance(v, list):
        return [_guard_value(x) for x in v[: EVIDENCE_MAX_BLOCKS + 1]] if not is_identity else [_guard_value(x) for x in v]
    if v is None or isinstance(v, (bool, int, float)):
        return v
    return {"_malformedObject": True}


def _evidence_head_tail(text: str, limit: int) -> str:
    if len(text) > limit:
        half = limit // 2
        text = str(text[:half]) + _MARKER + str(text[-half:])
    elif type(text) is not str:
        text = str(text)
    return str(
        _rust_bridge.call(
            "summary_evidence_head_tail",
            {"text": text, "limit": int(limit)},
        )
    )


def _preview(value, limit: int, depth: int = 0) -> str:
    return str(
        _rust_bridge.call(
            "summary_evidence_preview",
            {
                "value": _guard_value(value),
                "limit": int(limit),
                "depth": int(depth),
            },
        )
    )


def summary_evidence_parts(messages: list) -> dict[int, list[str]]:
    """Return atomic rows by message position without a newest-N prefilter."""
    window = []
    for message in messages:
        if not isinstance(message, dict):
            window.append({})
            continue
        clone = {}
        for key in ("role", "content", "name", "tool_call_id", "tool_calls", *_FIELDS):
            if key not in message:
                continue
            val = message[key]
            if key == "tool_calls" and isinstance(val, list):
                calls = []
                for c in val:
                    if not isinstance(c, dict):
                        continue
                    c_out = {}
                    if "id" in c:
                        c_out["id"] = _guard_value(c["id"], is_identity=True)
                    if "function" in c:
                        fn = c["function"]
                        if isinstance(fn, dict):
                            fn_out = {}
                            if "name" in fn:
                                fn_out["name"] = _guard_value(fn["name"], is_identity=True)
                            if "arguments" in fn:
                                fn_out["arguments"] = _guard_value(fn["arguments"])
                            c_out["function"] = fn_out
                        else:
                            c_out["function"] = _guard_value(fn)
                    calls.append(c_out)
                clone[key] = calls
            elif key in ("tool_call_id", "name", *_FIELDS):
                clone[key] = _guard_value(val, is_identity=True)
            else:
                clone[key] = _guard_value(val)
        window.append(clone)
    raw = _rust_bridge.call("summary_evidence_parts", {"messages": window})
    return {int(k): list(v) for k, v in raw.items()}
