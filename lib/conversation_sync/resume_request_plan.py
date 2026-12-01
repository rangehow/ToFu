"""Bounded cold Continue candidate from the canonical Turn context query.

Context validation, canonical selection digests, plain-row checks, and
tool-occurrence closure execute in `packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass, field, replace
import json
from typing import Literal

from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.dispatch_contract import ResumeSourceSnapshot, read_resume_source_snapshot

_rp = _rb.op("resume_plan")
_enc = _rb.encode_for_validation


@dataclass(frozen=True)
class SelectionWitness:
    status: Literal["selected", "verified_absent", "indeterminate"]
    candidate_digest: str
    content_digest: str | None = None


@dataclass(frozen=True)
class ColdResumeCandidate:
    source: ResumeSourceSnapshot
    messages_json: bytes = field(repr=False)
    history_digest: str
    anchor_json: bytes = field(repr=False)
    archive_witness: SelectionWitness | None = field(default=None, repr=False)
    continuation_witness: SelectionWitness | None = field(default=None, repr=False)
    readiness: str = field(default="unknown", init=False)

    @property
    def archive_presence(self):
        return (
            {"selected": "present", "verified_absent": "absent"}.get(self.archive_witness.status, "unknown")
            if self.archive_witness is not None else "unknown"
        )

    @property
    def continuation_selection(self):
        return self.continuation_witness.status if self.continuation_witness else "unknown"

    @property
    def missing_witnesses(self):
        unavailable = tuple(
            name for name, witness in (("continuation", self.continuation_witness), ("archive", self.archive_witness))
            if witness is None or witness.status == "indeterminate"
        )
        return (*unavailable, "policy", "tools", "route_subscription", "window")


def _selection_digest(value):
    return _rp("selection_digest", value=value)


def read_cold_resume_candidate(
    *, user_id: int, conversation_id: str, turn_id: str, attempt_id: str,
    projection_revision: int, history_digest: str,
    resume_anchor: dict | None = None, selection_config: dict | None = None,
) -> ColdResumeCandidate | str:
    from lib.agent_core.storage_errors import StorageError
    from lib.storage import get_storage_client

    if not isinstance(history_digest, str) or not _rp("is_valid_history_digest", value=history_digest):
        return "history_unavailable"
    source = read_resume_source_snapshot(
        user_id=user_id, conversation_id=conversation_id, turn_id=turn_id,
        attempt_id=attempt_id, projection_revision=projection_revision,
    )
    if isinstance(source, str):
        return source
    selection_config = deepcopy(selection_config)
    pin = {
        "attempt_id": attempt_id, "projection_revision": projection_revision,
        "history_digest": history_digest, "resume_anchor": resume_anchor,
        **({"selection": True} if selection_config is not None else {}),
    }
    try:
        context = get_storage_client().query("turn.context.read", {
            "user_id": user_id, "conversation_id": conversation_id, "turn_id": turn_id,
            "replay": False, "continue_plan": pin,
        }, deadline=5.0)
    except StorageError as exc:
        if exc.code == "turn_projection_stale":
            return "stale_context"
        if exc.code == "database_conflict":
            return "continue_ineligible"
        if (exc.code in ("unknown_operation", "operation_not_implemented")
                or (exc.code == "database_protocol_error" and str(exc) == "Unknown storage operation")):
            return "history_unavailable"
        raise
    validated = _rp(
        "validate_cold_context", context=_enc(context), turn_id=turn_id, attempt_id=attempt_id,
        projection_revision=projection_revision, source_status=source.source_status, history_digest=history_digest,
    )
    if validated["status"] != "ok":
        return validated["reason"]
    rows, normalized_rows = validated["rows"], validated["normalizedRows"]
    candidate = _build_text_candidate(
        source, normalized_rows, history_digest=validated["historyDigest"],
        anchor=validated["anchor"], user_id=user_id,
    )
    if not isinstance(candidate, ColdResumeCandidate) or selection_config is None:
        return candidate
    return _observe_selection(candidate, rows, normalized_rows[-1], context, selection_config,
                              user_id=user_id, conversation_id=conversation_id)


def _observe_selection(candidate, rows, normalized_target, context, config, *, user_id, conversation_id):
    from lib.conversation_sync.command_service import continue_retained_config
    from lib.tasks_pkg.compaction._resume_projection import resume_execution_digest, select_retained_text_archive
    from lib.tasks_pkg.model_replay import select_retained_text_continuation
    from lib.tasks_pkg.orchestrator._resume_state import prepare_resume_state

    source = candidate.source
    binding = _selection_digest([
        user_id, conversation_id, source.turn_id, source.attempt_id,
        source.projection_revision, candidate.history_digest, json.loads(candidate.anchor_json),
    ])
    inputs = _rp("validate_selection_inputs", context=_enc(context), row_count=len(rows))
    archive = continuation = ("indeterminate", None)
    if inputs is not None:
        proof = context["historyProof"]
        validated = {**inputs, "historyProof": proof, "proofEligible": context.get("proofEligible")}
        continuation = select_retained_text_continuation(
            rows, config, validated, conversation_id=conversation_id, user_id=user_id,
        )
        retained = prepare_resume_state(continue_retained_config(normalized_target))
        projection = normalized_target["projection"]
        config.pop("_resumeBackgroundDigest", None)
        config.update(
            _modelReplayHistoryProof=proof,
            _resumeExecutionDigest=resume_execution_digest(projection.get("content"), projection.get("thinking")),
        )
        archive = select_retained_text_archive(
            inputs["archives"], config, retained.checkpoint_tool_rounds,
            conversation_id=conversation_id, user_id=user_id, turn_id=source.turn_id,
        )

    def witness(observation):
        status, record = observation
        return SelectionWitness(status, binding, _selection_digest(record) if record is not None else None)

    return replace(candidate, archive_witness=witness(archive), continuation_witness=witness(continuation))


def _build_text_candidate(source, rows, *, history_digest, anchor, user_id):
    from lib.conversation_sync.command_service import continue_retained_config
    from lib.tasks_pkg.message_semantics import has_nested_model_media
    from lib.tasks_pkg.orchestrator._resume_state import ContinueResumeStateProtocolError, prepare_resume_state
    from lib.tool_results.tool_round_replay import scan_replayable_tool_round_prefix
    from lib.turn_lifecycle import project_turn_context
    from lib.turn_verdict import PAUSE_SETTLEMENT_CAUSES

    if rows[-1].get("actor") != "assistant" or any(not _rp("is_plain_row", row=row) for row in rows):
        return "unsupported_history"
    for row in rows:
        projection = row["projection"]
        rounds = projection.get("toolRounds", [])
        if (has_nested_model_media(projection) or not isinstance(rounds, list)
                or (row is not rows[-1] and scan_replayable_tool_round_prefix(rounds).blocked_position is not None)):
            return "unsupported_history"
    if any(row.get("status") != "completed" for row in rows[:-1]):
        return "unsupported_history"
    target = rows[-1]
    if (target.get("settlement") or {}).get("cause") in PAUSE_SETTLEMENT_CAUSES:
        return "unsupported_history"
    try:
        prepared = prepare_resume_state(continue_retained_config(target))
    except ContinueResumeStateProtocolError:
        return "unsupported_history"
    messages = project_turn_context(rows, {"excludeLast": True}, turn_id=source.turn_id, user_id=user_id)
    messages.extend(prepared.checkpoint_messages)
    if not _rp("closed_tool_occurrences", messages=messages):
        return "unsupported_history"
    if not messages:
        return "history_unavailable"
    return ColdResumeCandidate(
        source,
        json.dumps(messages, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode("utf-8"),
        history_digest,
        json.dumps(anchor, allow_nan=False, separators=(",", ":")).encode("utf-8"),
    )
