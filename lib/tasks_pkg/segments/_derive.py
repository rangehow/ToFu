"""lib/tasks_pkg/segments/_derive.py — lossless projections OFF the segment list.

These functions prove the three legacy channels (``content`` / ``thinking`` /
``toolRounds``) are loss-less *projections* of the ordered segment list:
``derive_content`` / ``derive_thinking`` / ``derive_tool_rounds``. Plus the
``deliverable_text`` compat accessor and the shared ``_rounds_view_from_segments``
rebuild that the projection module ``_project`` consumes.

Pure functions; no Flask, no DB, no LLM.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.log import get_logger
from lib.tool_results.tool_round_identity import (
    execution_batch_keys,
    execution_identity,
    execution_llm_round,
)
from lib.tool_results.tool_round_replay import SUPERSEDED_PROVIDER_ATTEMPT_FIELD

from lib.tasks_pkg.segments._types import SEG_THINKING, SEG_TEXT, SEG_TOOL_USE

logger = get_logger(__name__)


def derive_content(segments: list[dict[str, Any]]) -> str:
    """Project the deliverable answer string from the segment list.

    Byte-identical to today's ``task['content']``: the concatenation of
    ``text`` segments flagged ``deliverable`` (only the terminal round produces
    one in the current pipeline). Inter-round narration (``deliverable=False``)
    is excluded — this is the boundary the headless narrator fix (step 3) keys
    on.
    """
    return ''.join(
        s.get('text', '') for s in (segments or [])
        if isinstance(s, dict)
        and s.get('type') == SEG_TEXT
        and s.get('deliverable')
        and isinstance(s.get('text', ''), str)
    )


def derive_thinking(segments: list[dict[str, Any]]) -> str:
    """Project the reasoning string from the segment list.

    Byte-identical to today's ``task['thinking']`` (the terminal round's
    reasoning accumulator — per-round thinking lives on the tool_use rounds and
    is NOT part of this projection, matching the current channel semantics).
    """
    for s in (segments or []):
        if (isinstance(s, dict)
                and s.get('type') == SEG_THINKING and s.get('terminal')):
            return s.get('text', '') if isinstance(s.get('text'), str) else ''
    return ''


def _rounds_view_from_segments(segments: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Overlay segment-owned payloads on their occurrence-owning rounds.

    Segments own order, visible calls/results and each batch's prose/thinking.
    A rehydrated `_round` owns execution provenance and native continuity.
    Preserve that envelope intact so the shared causal scanner receives the
    same evidence as in direct round replay, independent of the outbound wire.
    In particular, a thin segment alone cannot prove a gateway child's
    receipt is already represented by its container.
    """
    # Pre-scan: per-batch prose + thinking (from the non-terminal text/thinking
    # segments assemble_segments emits once per llmRound batch).
    if not isinstance(segments, (list, tuple)):
        return []

    batch_text: dict[Any, str] = {}
    batch_think: dict[Any, str] = {}
    batch_sig: dict[Any, str] = {}
    batch_model_text: dict[Any, str] = {}
    ordered_batch_keys = execution_batch_keys(segments)
    for position, s in enumerate(segments):
        if not isinstance(s, dict):
            continue
        if s.get('terminal'):
            continue
        batch_key = ordered_batch_keys[position]
        st = s.get('type')
        if st == SEG_TEXT and not s.get('deliverable'):
            text = s.get('text')
            if isinstance(text, str):
                batch_text.setdefault(batch_key, text)
                model_text = s.get('modelText')
                if isinstance(model_text, str):
                    batch_model_text.setdefault(batch_key, model_text)
        elif st == SEG_THINKING:
            text = s.get('text')
            if isinstance(text, str):
                batch_think.setdefault(batch_key, text)
            if isinstance(s.get('signature'), str) and s['signature']:
                batch_sig.setdefault(batch_key, s['signature'])

    prose_fields = (
        ('assistantModelContent', batch_model_text),
        ('assistantContent', batch_text),
        ('thinking', batch_think),
        ('thinkingSignature', batch_sig),
    )
    rounds: list[dict[str, Any]] = []
    seen_prose_batches: set = set()
    for position, s in enumerate(segments):
        if not isinstance(s, dict) or s.get('type') != SEG_TOOL_USE:
            continue
        batch_key = ordered_batch_keys[position]
        first_in_batch = batch_key not in seen_prose_batches
        seen_prose_batches.add(batch_key)
        raw_result = s.get('result')
        result = raw_result if isinstance(raw_result, dict) else {}
        raw_origin = s.get('_round')
        origin = raw_origin if isinstance(raw_origin, Mapping) else None
        attempt_id, task_id = execution_identity(s if origin is None else origin)
        call_id = s.get('id', '')
        if call_id == '' and origin is not None and origin.get('toolCallId') is None:
            # Assembly spells an identity-free display row's absent id as ''.
            # Do not turn it into a malformed execution occurrence on replay.
            call_id = None
        replay_round = {
            **(origin or {}),
            'attemptId': attempt_id,
            'taskId': task_id,
            'llmRound': execution_llm_round(s),
            'toolCallId': call_id,
            'toolName': s.get('name', ''),
            'toolArgs': s.get('input', ''),
            'toolContent': result.get('content'),
            'status': result.get('status'),
        }
        # Clear absent projected values as well; the occurrence envelope
        # must not restore removed prose or stale modal results.
        if result.get('modelContent') is None:
            replay_round.pop('toolModelContent', None)
        else:
            replay_round['toolModelContent'] = result['modelContent']
        for field, by_batch in prose_fields:
            value = by_batch.get(batch_key) if first_in_batch else None
            if value:
                replay_round[field] = value
            else:
                replay_round.pop(field, None)
        if s.get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD) is True:
            replay_round[SUPERSEDED_PROVIDER_ATTEMPT_FIELD] = True
        rounds.append(replay_round)
    return rounds


def deliverable_text(task: dict[str, Any]) -> str:
    """The narration-free deliverable answer for a headless/compat consumer.

    THE single source of truth for "what text is the answer" on the compat
    surfaces (sync + streaming, OpenAI + Anthropic). Prefers the segment model
    (`derive_content` over `task['segments']`, i.e. concat of `deliverable:true`
    text — inter-round narration excluded by construction); falls back to
    `task['content']` when segments are absent (e.g. an in-flight task whose
    segments haven't been assembled yet at persist time). Both yield the same
    clean deliverable — `task['content']` is already narration-free post
    `_discard_pretool_prose` — so the fallback is safe, not lossy.
    """
    if not isinstance(task, dict):
        return ''
    segs = task.get('segments')
    if segs:
        return derive_content(segs)
    content = task.get('content')
    return content if isinstance(content, str) else ''


def derive_tool_rounds(segments: list[dict[str, Any]]) -> list:
    """Project the ordered tool-round list from the segment list.

    Byte-identical to ``_merge_tool_rounds(task)`` by construction — each
    ``tool_use`` segment mirrors its origin round under ``_round`` and this
    returns them in segment order (which is merged order).
    """
    return [s['_round'] for s in (segments or [])
            if isinstance(s, dict)
            and s.get('type') == SEG_TOOL_USE and '_round' in s]
