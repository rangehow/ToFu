"""Canonical stable content blocks for every public Turn projection (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

import orjson

from lib._core_lib_rust_bridge import call as _rust_call
from lib.swarm.presentation_budget import swarm_snapshot_for_browser
from lib.tasks_pkg.segments import (
    assemble_segments,
    merge_injected_note_segments,
    segments_to_json,
    tool_use_segment_from_round,
)

_SEGMENT_TYPES = frozenset({"text", "thinking", "tool_use", "system_note"})
_RESUMABLE_TURN_STATUSES = frozenset({"interrupted", "truncated"})
_BROWSER_TERMINAL_TURN_STATUSES = frozenset({
    "completed",
    "failed",
    "interrupted",
    "truncated",
})
_SNAPSHOT_PROJECTION_REFS_FIELD = "snapshotProjectionRefs"
_SNAPSHOT_CONTENT_MIN_BYTES = 128
_SNAPSHOT_REFERENCE_MIN_SAVINGS = 64
_SNAPSHOT_PROJECTION_MAX_REFERENCES = 4096
_INLINE_CONTENT_WRAPPER_BYTES = len(b'{"content":}')


def _shelper(name: str, **args: Any) -> Any:
    return _rust_call("segments.helper", {"name": name, "args": args}, sanitize=True, strict=False)


def _share_unchanged(src: Any, dst: Any) -> Any:
    if isinstance(src, Mapping) and isinstance(dst, dict):
        if len(src) == len(dst) and src.keys() == dst.keys():
            out = {k: _share_unchanged(src[k], dst[k]) for k in dst}
            if all(out[k] is src[k] for k in dst):
                return src
            return out
        return {k: _share_unchanged(src[k], v) if k in src else v for k, v in dst.items()}
    if isinstance(src, list) and isinstance(dst, list):
        if len(src) == len(dst):
            out = [_share_unchanged(s, d) for s, d in zip(src, dst)]
            if all(a is b for a, b in zip(out, src)):
                return src
            return out
        return dst
    if type(src) is type(dst) and src == dst:
        return src
    return dst


def _fallback_block_id(segment: Mapping[str, Any], position: int) -> str:
    return str(_shelper("fallback_block_id", segment=dict(segment), position=int(position)))


def _append_missing_live_tool_segments(
    segments: list[dict[str, Any]],
    tool_rounds: Any,
) -> list[dict[str, Any]]:
    if not isinstance(tool_rounds, list) or not tool_rounds:
        return segments
    missing = _shelper(
        "missing_live_tool_round_positions",
        segments=segments,
        tool_rounds=tool_rounds,
    )
    if not missing:
        return segments
    appended = [
        tool_use_segment_from_round(dict(tool_rounds[pos]), pos)
        for pos in missing
        if 0 <= pos < len(tool_rounds) and isinstance(tool_rounds[pos], Mapping)
    ]
    return [*segments, *segments_to_json(appended)]


def _normalize_sidecar_blocks(projection: dict[str, Any]) -> set[str]:
    res = _shelper("normalize_sidecar_blocks", projection=dict(projection))
    projection.clear()
    projection.update(res["projection"])
    return set(res.get("reserved") or ())


def _live_content_already_narrated(
    segments: list[dict[str, Any]],
    content: str,
    status: str,
) -> bool:
    return bool(
        _shelper(
            "live_content_already_narrated",
            segments=segments,
            content=str(content),
            status=str(status),
        )
    )


def _drop_narrated_live_terminal_mirror(
    segments: list[dict[str, Any]],
    projection: Mapping[str, Any],
    status: str,
) -> list[dict[str, Any]]:
    return list(
        _shelper(
            "drop_narrated_live_terminal_mirror",
            segments=segments,
            projection=dict(projection),
            status=str(status),
        )
    )


def _unique_rounds_by_call_id(tool_rounds: Any) -> dict[str, dict[str, Any]]:
    if not isinstance(tool_rounds, list):
        return {}
    indices = _shelper("unique_rounds_by_call_id", tool_rounds=tool_rounds)
    return {cid: tool_rounds[int(idx)] for cid, idx in indices.items()}


def _tool_segment_id_counts(segments: Any) -> dict[str, int]:
    if not isinstance(segments, list):
        return {}
    return dict(_shelper("tool_segment_id_counts", segments=segments))


def _tool_segment_matches_round(
    segment: Mapping[str, Any],
    round_record: Mapping[str, Any],
) -> bool:
    return bool(
        _shelper(
            "tool_segment_matches_round",
            segment=dict(segment),
            round_record=dict(round_record),
        )
    )


def _round_has_explicit_payload_compaction(round_record: Mapping[str, Any]) -> bool:
    return bool(
        _shelper(
            "round_has_explicit_payload_compaction",
            round_record=dict(round_record),
        )
    )


def _segment_result_from_round(round_record: Mapping[str, Any]) -> dict[str, Any]:
    return dict(_shelper("segment_result_from_round", round_record=dict(round_record)))


def projection_with_stable_segments(
    raw_projection: Any,
    *,
    actor: str = "assistant",
    status: str = "completed",
    injected_notes: Any = None,
) -> dict[str, Any]:
    """Return stable blocks, folding captured notes only at producer boundaries."""
    normalized_actor = str(actor or "assistant")
    normalized_status = str(status or "")
    has_notes = isinstance(injected_notes, list) and bool(injected_notes)
    prep = _rust_call(
        "segments.stable_prepare",
        {
            "raw_projection": dict(raw_projection) if isinstance(raw_projection, Mapping) else raw_projection,
            "actor": normalized_actor,
            "status": normalized_status,
            "has_injected_notes": has_notes,
        },
        sanitize=True,
        strict=False,
    )
    action = prep.get("action")
    projection = prep["projection"]
    if action == "done":
        return projection
    reserved_ids = prep.get("reservedIds") or []
    if action == "assemble":
        preserved_notes = prep.get("preservedNotes") or []
        task = {
            "content": str(projection.get("content") or ""),
            "thinking": str(projection.get("thinking") or ""),
        }
        assembled = assemble_segments(
            task,
            merged=(list(projection.get("toolRounds") or [])
                    if isinstance(projection.get("toolRounds"), list) else []),
        )
        segments = segments_to_json(assembled)
        segments = merge_injected_note_segments(segments, [
            {**note, "kind": note.get("noteKind") or "system-intervention"}
            for note in preserved_notes
        ])
        preserved_by_id = {
            note.get("blockId"): note for note in preserved_notes if note.get("blockId")
        }
        segments = [
            preserved_by_id.get(seg.get("blockId"), seg)
            if seg.get("type") == "system_note" else seg
            for seg in segments
        ]
        if has_notes:
            synced = _rust_call(
                "segments.stable_finalize",
                {
                    "projection": projection,
                    "segments": segments,
                    "actor": normalized_actor,
                    "status": normalized_status,
                    "reserved_ids": [],
                    "run_sync": True,
                },
                sanitize=True,
                strict=False,
            )
            merged_segs = merge_injected_note_segments(synced["segments"], injected_notes)
            return dict(
                _rust_call(
                    "segments.stable_finalize",
                    {
                        "projection": projection,
                        "segments": merged_segs,
                        "actor": normalized_actor,
                        "status": normalized_status,
                        "reserved_ids": reserved_ids,
                        "run_sync": False,
                    },
                    sanitize=True,
                    strict=False,
                )
            )
        return dict(
            _rust_call(
                "segments.stable_finalize",
                {
                    "projection": projection,
                    "segments": segments,
                    "actor": normalized_actor,
                    "status": normalized_status,
                    "reserved_ids": reserved_ids,
                    "run_sync": True,
                },
                sanitize=True,
                strict=False,
            )
        )
    if action == "append_missing_live":
        segments = list(prep.get("segments") or [])
        tool_rounds = projection.get("toolRounds") or []
        appended = [
            tool_use_segment_from_round(dict(tool_rounds[pos]), pos)
            for pos in (prep.get("missingRoundPositions") or [])
            if 0 <= pos < len(tool_rounds) and isinstance(tool_rounds[pos], Mapping)
        ]
        segments = [*segments, *segments_to_json(appended)]
        if has_notes:
            synced = _rust_call(
                "segments.stable_finalize",
                {
                    "projection": projection,
                    "segments": segments,
                    "actor": normalized_actor,
                    "status": normalized_status,
                    "reserved_ids": [],
                    "run_sync": True,
                },
                sanitize=True,
                strict=False,
            )
            segments = merge_injected_note_segments(synced["segments"], injected_notes)
            return dict(
                _rust_call(
                    "segments.stable_finalize",
                    {
                        "projection": projection,
                        "segments": segments,
                        "actor": normalized_actor,
                        "status": normalized_status,
                        "reserved_ids": reserved_ids,
                        "run_sync": False,
                    },
                    sanitize=True,
                    strict=False,
                )
            )
        return dict(
            _rust_call(
                "segments.stable_finalize",
                {
                    "projection": projection,
                    "segments": segments,
                    "actor": normalized_actor,
                    "status": normalized_status,
                    "reserved_ids": reserved_ids,
                    "run_sync": True,
                },
                sanitize=True,
                strict=False,
            )
        )
    segments = merge_injected_note_segments(list(prep.get("segments") or []), injected_notes)
    return dict(
        _rust_call(
            "segments.stable_finalize",
            {
                "projection": projection,
                "segments": segments,
                "actor": normalized_actor,
                "status": normalized_status,
                "reserved_ids": reserved_ids,
                "run_sync": False,
            },
            sanitize=True,
            strict=False,
        )
    )


def public_turn_with_stable_segments(raw_turn: Any) -> Any:
    """Adapt settled history while preserving every live revision's wire base."""
    if not isinstance(raw_turn, Mapping) or not isinstance(
        raw_turn.get("projection"), Mapping
    ):
        return raw_turn
    if raw_turn.get("status") in {"pending", "running"}:
        return raw_turn
    turn = dict(raw_turn)
    turn["projection"] = projection_with_stable_segments(
        turn["projection"],
        actor=str(turn.get("actor") or "assistant"),
        status=str(turn.get("status") or "completed"),
    )
    return turn


def _is_turn_record(value: Any) -> bool:
    return (
        isinstance(value, Mapping)
        and "turnId" in value
        and "projectionRevision" in value
        and isinstance(value.get("projection"), Mapping)
    )


def public_value_with_stable_segments(value: Any) -> Any:
    """Adapt nested public Turns without rewriting live replay baselines."""
    if isinstance(value, list):
        return [public_value_with_stable_segments(item) for item in value]
    if not isinstance(value, Mapping):
        return value
    if _is_turn_record(value):
        return public_turn_with_stable_segments(value)
    return {
        key: public_value_with_stable_segments(item)
        for key, item in value.items()
    }


def _public_turn_records(turns: Any) -> Any:
    if not isinstance(turns, list):
        return turns
    adapted = [
        public_turn_with_stable_segments(turn) if _is_turn_record(turn) else turn
        for turn in turns
    ]
    if all(new is old for new, old in zip(adapted, turns)):
        return turns
    return adapted


def public_change_with_stable_segments(change: Any) -> Any:
    """Adapt the TurnRecords one ConversationChange carries; share the rest."""
    if not isinstance(change, Mapping):
        return change
    payload = change.get("payload")
    if not isinstance(payload, Mapping):
        return change
    if change.get("type") != "attempt.event":
        turns = payload.get("turns")
        adapted = _public_turn_records(turns)
        if adapted is turns:
            return change
        return {**change, "payload": {**payload, "turns": adapted}}
    attempt = payload.get("event")
    body = attempt.get("payload") if isinstance(attempt, Mapping) else None
    if not isinstance(body, Mapping):
        return change
    turns = body.get("turns")
    adapted = _public_turn_records(turns)
    if adapted is turns:
        return change
    return {
        **change,
        "payload": {
            **payload,
            "event": {**attempt, "payload": {**body, "turns": adapted}},
        },
    }


def projection_without_provider_replay(projection: Any) -> Any:
    """Omit provider replay evidence by path, for every Turn status."""
    if not isinstance(projection, Mapping):
        return projection
    res = _rust_call(
        "segments.without_provider_replay",
        {"projection": dict(projection)},
        sanitize=True,
        strict=False,
    )
    return _share_unchanged(projection, res["value"]) if res.get("changed") else projection


def turn_without_provider_replay(turn: Any) -> Any:
    """Apply ``projection_without_provider_replay`` to one TurnRecord."""
    if not isinstance(turn, Mapping) or not isinstance(turn.get("projection"), Mapping):
        return turn
    res = _rust_call(
        "segments.turn_without_provider_replay",
        {"turn": dict(turn)},
        sanitize=True,
        strict=False,
    )
    return _share_unchanged(turn, res["value"]) if res.get("changed") else turn


def projection_patch_without_provider_replay(patch: Any) -> Any:
    """Transform one stored projection patch into the omitted view."""
    if not isinstance(patch, Mapping):
        return patch
    res = _rust_call(
        "segments.patch_without_provider_replay",
        {"patch": dict(patch)},
        sanitize=True,
        strict=False,
    )
    return _share_unchanged(patch, res["value"]) if res.get("changed") else patch


def change_without_provider_replay(change: Any) -> Any:
    """Apply the omitted view to every projection, patch and Turn of a change."""
    if not isinstance(change, Mapping):
        return change
    res = _rust_call(
        "segments.change_without_provider_replay",
        {"change": dict(change)},
        sanitize=True,
        strict=False,
    )
    return _share_unchanged(change, res["value"]) if res.get("changed") else change


def _budget_swarm_snapshots_in_rounds(tool_rounds: Any) -> Any:
    if not isinstance(tool_rounds, list):
        return tool_rounds
    changed = False
    out = []
    for item in tool_rounds:
        if isinstance(item, Mapping) and "_swarmSnapshot" in item:
            src_snap = item.get("_swarmSnapshot")
            budgeted = swarm_snapshot_for_browser(src_snap)
            if budgeted is not src_snap:
                out.append({**item, "_swarmSnapshot": budgeted})
                changed = True
                continue
        out.append(item)
    return out if changed else tool_rounds


def projection_with_reference_tool_segments(
    stable_projection: Any,
    *,
    status: str,
) -> Any:
    """Deduplicate settled tool blocks against their sibling round authority."""
    turn_status = str(status or "")
    if (
        turn_status not in _BROWSER_TERMINAL_TURN_STATUSES
        or not isinstance(stable_projection, Mapping)
    ):
        return stable_projection
    source_rounds = stable_projection.get("toolRounds")
    budgeted_rounds = _budget_swarm_snapshots_in_rounds(source_rounds)
    input_proj = (
        {**stable_projection, "toolRounds": budgeted_rounds}
        if budgeted_rounds is not source_rounds
        else dict(stable_projection)
    )
    res = _rust_call(
        "segments.with_reference_tool_segments",
        {"stable_projection": input_proj, "status": turn_status},
        sanitize=True,
        strict=False,
    )
    if res.get("changed"):
        return _share_unchanged(input_proj, res["value"])
    return input_proj if budgeted_rounds is not source_rounds else stable_projection


def turn_with_reference_tool_segments(stable_turn: Any) -> Any:
    """Return one stable TurnRecord in the request-local reference view."""
    if not isinstance(stable_turn, Mapping) or not isinstance(
        stable_turn.get("projection"), Mapping
    ):
        return stable_turn
    projection = projection_with_reference_tool_segments(
        stable_turn["projection"],
        status=str(stable_turn.get("status") or ""),
    )
    if projection is stable_turn["projection"]:
        return stable_turn
    return {**stable_turn, "projection": projection}


def turns_with_reference_tool_segments(stable_turns: Any) -> Any:
    """Project a Turn list without recursively copying conversation payloads."""
    if not isinstance(stable_turns, list):
        return stable_turns
    return [turn_with_reference_tool_segments(turn) for turn in stable_turns]


def projection_with_restored_browser_evidence(
    projection: Any,
    authority: Any,
) -> Any:
    """Restore server evidence a browser view omitted from a client edit."""
    if not isinstance(projection, Mapping) or not isinstance(authority, Mapping):
        return projection
    res = _rust_call(
        "segments.with_restored_browser_evidence",
        {"projection": dict(projection), "authority": dict(authority)},
        sanitize=True,
        strict=False,
    )
    changed = bool(res.get("changed"))
    restored = res["value"] if changed else dict(projection)
    c_rounds = restored.get("toolRounds")
    a_rounds = authority.get("toolRounds")
    if isinstance(c_rounds, list) and isinstance(a_rounds, list):
        by_id: dict[str, Any] = {}
        dups: set[str] = set()
        for ar in a_rounds:
            if isinstance(ar, Mapping):
                cid = str(ar.get("toolCallId") or "").strip()
                if cid:
                    if cid in by_id:
                        dups.add(cid)
                    else:
                        by_id[cid] = ar
        for d in dups:
            by_id.pop(d, None)
        same_ids = len(c_rounds) == len(a_rounds) and all(
            (str(c.get("toolCallId") or "").strip() if isinstance(c, Mapping) else None)
            == (str(a.get("toolCallId") or "").strip() if isinstance(a, Mapping) else None)
            for c, a in zip(c_rounds, a_rounds)
        )
        new_rounds = list(c_rounds)
        swarm_changed = False
        for idx, cr in enumerate(c_rounds):
            if not isinstance(cr, Mapping) or "_swarmSnapshot" not in cr:
                continue
            src = a_rounds[idx] if same_ids else by_id.get(str(cr.get("toolCallId") or "").strip())
            if not isinstance(src, Mapping):
                continue
            snap = src.get("_swarmSnapshot")
            client_snap = cr.get("_swarmSnapshot")
            if (
                snap is not None
                and client_snap is not None
                and client_snap != snap
                and client_snap == swarm_snapshot_for_browser(snap)
            ):
                new_rounds[idx] = {**cr, "_swarmSnapshot": snap}
                swarm_changed = True
        if swarm_changed:
            restored["toolRounds"] = new_rounds
            changed = True
    if not changed:
        return projection
    return _share_unchanged(authority, _share_unchanged(projection, restored))


def _contains_lone_surrogate(value: Any) -> bool:
    if isinstance(value, str):
        try:
            value.encode("utf-8")
            return False
        except UnicodeEncodeError:
            return True
    if isinstance(value, list):
        return any(_contains_lone_surrogate(item) for item in value)
    if isinstance(value, Mapping):
        return any(
            _contains_lone_surrogate(k) or _contains_lone_surrogate(v)
            for k, v in value.items()
        )
    return False


def _turns_with_referenced_projection_fields(
    stable_turns: Any,
) -> tuple[Any, dict[str, dict[str, Any]]]:
    if not isinstance(stable_turns, list):
        return stable_turns, {}
    # Filter turns with lone surrogates out of Rust transport (orjson rejects them inline).
    safe_turns = [
        None if _contains_lone_surrogate(turn) else turn
        for turn in stable_turns
    ]
    candidates = _shelper("reference_field_candidates", stable_turns=safe_turns)
    if not candidates:
        return stable_turns, {}
    replacements: dict[int, dict[str, Any]] = {}
    projection_refs: dict[str, dict[str, Any]] = {}
    ref_count = 0
    for cand in candidates:
        if ref_count >= _SNAPSHOT_PROJECTION_MAX_REFERENCES:
            break
        turn_idx = int(cand["turnIdx"])
        turn_id = str(cand["turnId"])
        turn = stable_turns[turn_idx]
        proj = turn["projection"]
        turn_refs: dict[str, Any] = {}
        proj_copy: dict[str, Any] | None = None
        cbid = cand.get("contentBlockId")
        if cbid is not None:
            content = proj["content"]
            try:
                encoded_size = len(orjson.dumps(content))
                ref_size = len(orjson.dumps({turn_id: {"content": cbid}}))
            except TypeError:
                encoded_size = 0
                ref_size = 0
            if (
                encoded_size >= _SNAPSHOT_CONTENT_MIN_BYTES
                and encoded_size + _INLINE_CONTENT_WRAPPER_BYTES
                >= ref_size + _SNAPSHOT_REFERENCE_MIN_SAVINGS
            ):
                proj_copy = dict(proj)
                proj_copy.pop("content", None)
                turn_refs["content"] = cbid
                ref_count += 1
        rt_cands = cand.get("roundThinking") or []
        projected_rounds: list[Any] | None = None
        round_thinking_refs: dict[str, str] = {}
        if rt_cands and ref_count < _SNAPSHOT_PROJECTION_MAX_REFERENCES:
            source_rounds = proj["toolRounds"]
            for rc in rt_cands:
                if ref_count >= _SNAPSHOT_PROJECTION_MAX_REFERENCES:
                    break
                r_idx = int(rc["roundIdx"])
                cid = str(rc["toolCallId"])
                tbid = str(rc["blockId"])
                thinking = source_rounds[r_idx]["thinking"]
                try:
                    inline_sz = len(orjson.dumps({"thinking": thinking}))
                    ref_sz = len(orjson.dumps({cid: tbid}))
                except TypeError:
                    continue
                if inline_sz >= _SNAPSHOT_CONTENT_MIN_BYTES and inline_sz - ref_sz >= _SNAPSHOT_REFERENCE_MIN_SAVINGS:
                    if projected_rounds is None:
                        projected_rounds = list(source_rounds)
                    rcopy = dict(source_rounds[r_idx])
                    rcopy.pop("thinking", None)
                    projected_rounds[r_idx] = rcopy
                    round_thinking_refs[cid] = tbid
                    ref_count += 1
        if round_thinking_refs:
            turn_refs["roundThinking"] = round_thinking_refs
        if not turn_refs:
            continue
        updated_proj = proj_copy if proj_copy is not None else dict(proj)
        if projected_rounds is not None:
            updated_proj["toolRounds"] = projected_rounds
        replacements[turn_idx] = {**turn, "projection": updated_proj}
        projection_refs[turn_id] = turn_refs
    if not replacements:
        return stable_turns, {}
    return [replacements.get(idx, turn) for idx, turn in enumerate(stable_turns)], projection_refs


def _turns_with_shared_tool_documents(
    stable_turns: Any,
) -> tuple[Any, dict[str, Any]]:
    if not isinstance(stable_turns, list):
        return stable_turns, {}
    res = _rust_call(
        "segments.turns_with_shared_tool_documents",
        {"stable_turns": stable_turns},
        sanitize=True,
        strict=False,
    )
    docs = res.get("sharedDocuments") or {}
    return (_share_unchanged(stable_turns, res["turns"]) if docs else stable_turns), docs


def _turns_with_lazy_legacy_images(
    turns: Any,
    *,
    conversation_id: Any,
    owner_cache_scope: str,
) -> Any:
    if not isinstance(turns, list):
        return turns
    res = _rust_call(
        "segments.turns_with_lazy_legacy_images",
        {
            "turns": turns,
            "conversation_id": conversation_id,
            "owner_cache_scope": owner_cache_scope,
        },
        sanitize=True,
        strict=False,
    )
    return _share_unchanged(turns, res)


def snapshot_with_reference_tool_segments(
    stable_snapshot: Any,
    *,
    owner_cache_scope: str = "",
    lazy_tool_results: bool = False,
    provider_replay: str = "full",
) -> Any:
    """Build the generated browser's exact, request-local snapshot view."""
    if not isinstance(stable_snapshot, Mapping):
        return stable_snapshot
    referenced = dict(stable_snapshot)
    referenced.pop("sharedToolDocuments", None)
    referenced.pop(_SNAPSHOT_PROJECTION_REFS_FIELD, None)
    referenced_turns = turns_with_reference_tool_segments(
        stable_snapshot.get("turns")
    )
    if provider_replay == "none" and isinstance(referenced_turns, list):
        referenced_turns = [
            turn_without_provider_replay(turn) for turn in referenced_turns
        ]
    referenced_turns = _turns_with_lazy_legacy_images(
        referenced_turns,
        conversation_id=stable_snapshot.get("conversationId"),
        owner_cache_scope=owner_cache_scope,
    )
    referenced_turns, projection_references = (
        _turns_with_referenced_projection_fields(referenced_turns)
    )
    if lazy_tool_results:
        from lib.conversation_sync.tool_results import turns_with_lazy_tool_results

        referenced_turns = turns_with_lazy_tool_results(
            referenced_turns,
            conversation_id=stable_snapshot.get("conversationId"),
            owner_scope=owner_cache_scope,
        )
    referenced_turns, shared_documents = _turns_with_shared_tool_documents(
        referenced_turns
    )
    referenced["turns"] = referenced_turns
    if shared_documents:
        referenced["sharedToolDocuments"] = shared_documents
    if projection_references:
        referenced[_SNAPSHOT_PROJECTION_REFS_FIELD] = projection_references
    return referenced


__all__ = [
    "change_without_provider_replay",
    "projection_patch_without_provider_replay",
    "projection_with_reference_tool_segments",
    "projection_with_restored_browser_evidence",
    "projection_with_stable_segments",
    "projection_without_provider_replay",
    "public_change_with_stable_segments",
    "public_turn_with_stable_segments",
    "public_value_with_stable_segments",
    "snapshot_with_reference_tool_segments",
    "turn_with_reference_tool_segments",
    "turn_without_provider_replay",
    "turns_with_reference_tool_segments",
]
