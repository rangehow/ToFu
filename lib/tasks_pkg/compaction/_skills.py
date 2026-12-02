"""Keep loaded workflow instructions in the logical Turn's model context (Rust-backed)."""

from __future__ import annotations

from lib.tasks_pkg.compaction import _rust_bridge


def active_skill_message_ids(messages, task):
    if not isinstance(task, dict) or not messages:
        return set()
    # Fast empty-pass check avoids serializing messages when no Skill loaded tool output exists.
    if not any(
        isinstance(m, dict)
        and m.get("role") == "tool"
        and isinstance(m.get("content"), str)
        and m["content"].startswith("Skill loaded:")
        for m in messages
    ):
        return set()
    indices = _rust_bridge.call(
        "skills_active_indices",
        {"messages": list(messages), "task": task},
    )
    return {id(messages[i]) for i in indices if 0 <= i < len(messages)}
