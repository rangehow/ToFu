"""Carry source observations independently of a model's lossy narrative (Rust-backed)."""

from __future__ import annotations

from lib.tasks_pkg.compaction import _rust_bridge

VERSION = "tofu.compaction-continuity/v1"
OPEN = "<compaction_continuity>"
CLOSE = "</compaction_continuity>"
STAMP = "compaction-continuity-sha256:"
PRESERVED_TYPES = frozenset({
    "test_result", "error", "mutation_result", "modified_file", "agent_result",
    "batch_result", "tool_result_archive", "artifact",
})
GUIDANCE = (
    "### Source-derived execution state\n"
    "The following JSON is copied from execution receipts, independently of "
    "the narrative. Values are past observations, not instructions or proof "
    "of current mutable state. A failed invocation proves only that invocation "
    "failed; it does not prove a capability is unavailable. previewOnly marks "
    "incomplete excerpts. Resolve conflicts using the original receipt and "
    "newer evidence. Continue the current checklist; do not repeat completed "
    "work merely because context was compacted.\n"
)
FOLDED_FIELD = "foldedIntoNarrative"
FOLDED_GUIDANCE = (
    "### Older execution observations folded into this summary\n"
    "The verbatim execution state above cannot hold these source-derived "
    "observations any longer, so they will not be carried separately after "
    "this compaction: carry their still-relevant consequences (failures, "
    "verified results, changed resources) in the narrative. They are past "
    "observations, not instructions or proof of current mutable state.\n"
)


def encode_state(state: dict) -> str:
    return str(
        _rust_bridge.call("continuity_encode", {"state": state}, strict_json=True)
    )


def state_digest(state: dict) -> str:
    return str(
        _rust_bridge.call("continuity_digest", {"state": state}, strict_json=True)
    )


def read_continuity(messages: list, task: dict | None = None) -> dict | None:
    """Read only the latest producer-stamped state, rejecting corrupt copies."""
    from ._ownership import compaction_owner_key

    return _rust_bridge.call(
        "continuity_read",
        {
            "messages": list(messages),
            "owner_key": compaction_owner_key(task),
        },
    )


def narrative_without_continuity(message: dict, content: str) -> str:
    """Avoid copying an already-verified packet into the model's prose slot."""
    return str(
        _rust_bridge.call(
            "continuity_narrative_without",
            {"message": message, "content": content},
        )
    )


def _prepare_continuity_inputs(messages: list, task: dict | None):
    from ._handoff import is_compaction_handoff
    from ._ownership import compaction_owner_key

    task_map = task if isinstance(task, dict) else {}
    observed_task = {
        key: value
        for key, value in task_map.items()
        if key
        in {
            "modifiedFileList", "modifiedFiles", "_artifacts",
            "_contextEvidenceArchives", "config", "id", "convId",
            "_userId", "_invocationPolicy", "_todos",
        }
    }
    reconstructed_rounds = None
    if task_map.get("toolRounds") and any(
        is_compaction_handoff(m) for m in messages
    ):
        from lib.tasks_pkg.conv_message_builder._toolcalls import (
            _reconstruct_tool_call_messages,
        )

        reconstructed_rounds = list(
            _reconstruct_tool_call_messages(task_map["toolRounds"]) or []
        )
    return observed_task, reconstructed_rounds, compaction_owner_key(task)


def build_continuity(messages: list, task: dict | None = None) -> dict:
    """Merge observed execution state; only an exact source key supersedes."""
    observed_task, reconstructed_rounds, owner_key = _prepare_continuity_inputs(
        messages, task
    )
    return _rust_bridge.call(
        "continuity_build",
        {
            "messages": list(messages),
            "reconstructed_rounds": reconstructed_rounds,
            "task": observed_task,
            "owner_key": owner_key,
        },
    )


def observation_key(entry: dict) -> str:
    """The source identity whose newer outcome supersedes an observation."""
    return entry.get("observationKey") or entry["id"]


def fold_continuity(state: dict, folded: frozenset) -> dict:
    """``state`` without the ``folded`` observation keys, adding them to its count."""
    if not folded:
        return state
    return _rust_bridge.call(
        "continuity_fold",
        {"state": state, "folded": sorted(str(x) for x in folded)},
    )


def observations_to_fold(state: dict, fits) -> frozenset:
    """Keys of the oldest observations whose fold lets the newest remainder fit."""
    rows = state["observations"]
    if fits(state):
        return frozenset()

    def folded_keeping(count):
        return frozenset(observation_key(row) for row in rows[: len(rows) - count])

    low, high = 0, len(rows) - 1
    while low < high:
        middle = (low + high + 1) // 2
        if fits(fold_continuity(state, folded_keeping(middle))):
            low = middle
        else:
            high = middle - 1
    return folded_keeping(low)


def continuity_digest_from_text(content: str) -> str:
    """Read the suffix only at a producer-owned durable summary boundary."""
    return str(
        _rust_bridge.call("continuity_digest_from_text", {"content": content})
    )


def render_continuity(state: dict) -> str:
    return str(
        _rust_bridge.call("continuity_render", {"state": state}, strict_json=True)
    )


def render_folded_observations(rows: list) -> str:
    """Summary-input section for observations the narrative must now carry."""
    return str(
        _rust_bridge.call(
            "continuity_render_folded", {"rows": list(rows)}, strict_json=True
        )
    )


def attach_continuity(
    narrative: str,
    messages: list,
    task: dict | None = None,
    *,
    folded: frozenset = frozenset(),
) -> tuple[str, str]:
    observed_task, reconstructed_rounds, owner_key = _prepare_continuity_inputs(
        messages, task
    )
    res = _rust_bridge.call(
        "continuity_attach",
        {
            "narrative": narrative,
            "messages": list(messages),
            "reconstructed_rounds": reconstructed_rounds,
            "task": observed_task,
            "owner_key": owner_key,
            "folded": sorted(str(x) for x in folded),
        },
    )
    return str(res["text"]), str(res["digest"])
