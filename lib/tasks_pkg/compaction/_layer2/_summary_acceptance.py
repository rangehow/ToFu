"""Attach verified source continuity to complete L2 model prose (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger("lib.tasks_pkg.compaction._layer2._compact")


@dataclass(frozen=True, slots=True)
class AcceptedSummary:
    """Full recoverable handoff plus its separately persisted narrative."""

    text: str
    turn_diff_included: bool
    continuity_digest: str = ""
    archive_text: str = ""


def accept_summary(
    summary_text: str,
    messages: list,
    task: dict | None,
    *,
    fallback: bool,
    recent_files_block: str,
    turn_diff_block: str,
    turn_diff_included: bool,
    result_meta: dict,
    log_prefix: str,
    recovery_max_chars: int,
    continuity_fold: frozenset = frozenset(),
) -> AcceptedSummary | str:
    """Return validated/decorated text or the unchanged-input refusal message."""
    decorated = _rust_bridge.call(
        "l2_accept_summary_decorate",
        {
            "summary_text": summary_text,
            "fallback": bool(fallback),
            "recent_files_block": recent_files_block or "",
            "turn_diff_block": turn_diff_block or "",
            "turn_diff_included": bool(turn_diff_included),
            "recovery_max_chars": int(recovery_max_chars),
        },
    )
    summary_text = str(decorated["text"])
    turn_diff_included = bool(decorated["turnDiffIncluded"])
    if decorated.get("droppedExtras"):
        logger.warning(
            "%s [Compact] Recovery receipt extras exceeded %d chars; "
            "dropped optional blocks to preserve the global budget",
            log_prefix,
            recovery_max_chars,
        )

    from lib.tasks_pkg.compaction._continuity import attach_continuity

    narrative = summary_text
    try:
        summary_text, digest = attach_continuity(
            summary_text, messages, task, folded=continuity_fold
        )
    except (ValueError, TypeError) as exc:
        logger.warning("%s [Compact] continuity validation refused: %s", log_prefix, exc)
        result_meta.update(compacted=False, summaryFailureReason="continuity_invalid")
        return "Compaction continuity could not be verified; original context preserved."
    result_meta["continuityDigest"] = digest
    result_meta["archive_summary_text"] = narrative
    return AcceptedSummary(summary_text, turn_diff_included, digest, narrative)
