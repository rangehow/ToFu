"""Layer 2 — summary prompt + input-formatting helpers (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import (
    _SUMMARY_MAX_TOKENS,
    summary_input_char_cap,
)
from lib.tasks_pkg.compaction._layer2._summary_evidence import (
    _FIELDS as _EVIDENCE_FIELDS,
    _guard_value as _guard_evidence_value,
)
from lib.tasks_pkg.compaction._tokens import (
    _coordinator_working_set,
    _get_context_limit,
    _usable_context,
)

logger = get_logger(__name__)

_SUMMARY_SYSTEM_PROMPT = str(
    _rust_bridge.call("prompt_system_prompt", {"is_coordinator": False})
)
_LATEST_ASSISTANT_MAX_CHARS = 8_000
_ELISION_MARKER = "\n\n... [middle of conversation elided for summary] ...\n\n"


def summary_system_prompt(task: dict | None = None) -> str:
    """The summary system prompt for this task's role."""
    is_coord = bool(_coordinator_working_set(task))
    return str(_rust_bridge.call("prompt_system_prompt", {"is_coordinator": is_coord}))


def _receipt_body_from_text(content) -> str:
    if not isinstance(content, str):
        return ""
    return str(_rust_bridge.call("prompt_receipt_body", {"content": content}))


def _extract_prior_receipt(messages: list) -> str:
    """Body of the most recent earlier compaction receipt in ``messages``."""
    if not isinstance(messages, list):
        return ""
    return str(
        _rust_bridge.call("prompt_extract_prior_receipt", {"messages": messages})
    )


def _extract_latest_assistant_conclusions(messages: list) -> str:
    """Natural-language wrap-up of the most recently completed assistant turn."""
    if not isinstance(messages, list):
        return ""
    return str(
        _rust_bridge.call("prompt_extract_latest_assistant", {"messages": messages})
    )


def _build_summary_user_content(
    *,
    anchor_text: str,
    latest_user_message: str = "",
    formatted_history: str,
    formatted_ledger: str = "",
    prior_receipt: str = "",
    latest_assistant_conclusions: str = "",
) -> str:
    """Build the summary model's input: verbatim goal evidence + history."""
    return str(
        _rust_bridge.call(
            "prompt_build_user_content",
            {
                "anchor_text": anchor_text or "",
                "latest_user_message": latest_user_message or "",
                "formatted_history": formatted_history or "",
                "formatted_ledger": formatted_ledger or "",
                "prior_receipt": prior_receipt or "",
                "latest_assistant_conclusions": latest_assistant_conclusions or "",
            },
        )
    )


def _extract_summary_objective(summary_text: str) -> str:
    """Body text of the receipt's ``### Objective`` section."""
    return str(
        _rust_bridge.call(
            "prompt_extract_objective", {"summary_text": summary_text or ""}
        )
    )


def _ensure_summary_objective(summary_text: str, *, anchor_text: str = "") -> str:
    """Normalize a receipt without manufacturing a missing Objective."""
    return str(
        _rust_bridge.call(
            "prompt_ensure_objective", {"summary_text": summary_text or ""}
        )
    )


def _prepare_messages_for_summary_rpc(messages: list) -> list:
    out = []
    for msg in messages:
        if not isinstance(msg, dict):
            out.append({})
            continue
        role = msg.get("role")
        clone = dict(msg)
        if role == "tool":
            if "content" in clone:
                clone["content"] = _guard_evidence_value(clone["content"])
            for k in ("tool_call_id", "name", *_EVIDENCE_FIELDS):
                if k in clone:
                    clone[k] = _guard_evidence_value(clone[k], is_identity=True)
        elif role == "assistant" and isinstance(clone.get("tool_calls"), list):
            calls = []
            for c in clone["tool_calls"]:
                if not isinstance(c, dict):
                    continue
                c_out = {}
                if "id" in c:
                    c_out["id"] = _guard_evidence_value(c["id"], is_identity=True)
                if "function" in c:
                    fn = c["function"]
                    if isinstance(fn, dict):
                        fn_out = {}
                        if "name" in fn:
                            fn_out["name"] = _guard_evidence_value(
                                fn["name"], is_identity=True
                            )
                        if "arguments" in fn:
                            fn_out["arguments"] = _guard_evidence_value(
                                fn["arguments"]
                            )
                        c_out["function"] = fn_out
                    else:
                        c_out["function"] = _guard_evidence_value(fn)
                calls.append(c_out)
            clone["tool_calls"] = calls
        out.append(clone)
    return out


def _format_messages_for_summary(
    messages: list,
    char_budget: int | None = None,
    *,
    measurement_out: dict | None = None,
) -> str:
    """Render messages as readable text for the summary LLM."""
    res = _rust_bridge.call(
        "prompt_format_messages",
        {
            "messages": _prepare_messages_for_summary_rpc(list(messages)),
            "char_budget": int(char_budget) if char_budget is not None else None,
        },
    )
    formatted = str(res["formatted"])
    if measurement_out is not None:
        measurement_out.update(
            fullChars=int(res["fullChars"]),
            renderedChars=int(res["renderedChars"]),
        )
    return formatted


def _elide_to_budget(parts: list[tuple[str, str]], char_budget: int) -> str:
    """Elide middle non-human prose, never live or historical human evidence."""
    return str(
        _rust_bridge.call(
            "prompt_elide_to_budget",
            {
                "parts": [[str(r), str(p)] for r, p in parts],
                "char_budget": int(char_budget),
            },
        )
    )


def _summary_input_token_capacity(task: dict | None) -> int:
    """Tokens one summary request may carry within the summarizer's window."""
    try:
        usable = _usable_context(_get_context_limit(task))
    except Exception as e:
        logger.debug("[Compact] usable-context lookup failed, using 96k fallback: %s", e)
        usable = 96_000
    return int(
        _rust_bridge.call("prompt_input_token_capacity", {"usable": int(usable)})
    )


def _summary_input_char_budget(task: dict | None) -> int:
    """Char ceiling for the summary LLM's INPUT, sized to the model window."""
    input_token_budget = _summary_input_token_capacity(task)
    return int(
        _rust_bridge.call(
            "prompt_input_char_budget",
            {
                "cap": int(summary_input_char_cap()),
                "input_token_budget": int(input_token_budget),
            },
        )
    )
