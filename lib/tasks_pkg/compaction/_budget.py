"""Layer 0 — per-tool and per-round tool-result budgeting (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import json
from typing import Any, Callable, Mapping

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import (
    _BUDGET_EXEMPT_TOOLS, _DEFAULT_TOOL_RESULT_MAX, _SINGLE_RESULT_HARD_CEILING_CHARS,
    MAX_ROUND_TOOL_RESULTS_CHARS, TOOL_RESULT_MAX_CHARS,
)
from lib.tasks_pkg.compaction._persist import _human_size, _persist_to_disk

logger = get_logger(__name__)

TOOL_RESULT_V2_MAX_TOKENS = 8_000
ROUND_TOOL_RESULT_V2_MAX_TOKENS = 24_000
SOURCE_TOOL_RESULT_V2_MAX_TOKENS = ROUND_TOOL_RESULT_V2_MAX_TOKENS

_SUMMARY_TRUNCATION_MARKER = "\n… [summary truncated]"
_ARTIFACT_CONTINUATION_MARKER = "\n… [truncated; continue with read_tool_artifact using the envelope's artifactRef as artifact_ref and its cursor]"
_ARTIFACT_RESUME_MARKER = "\n… [truncated; this preview already shows the start of the result — continue with read_tool_artifact using the envelope's artifactRef as artifact_ref and its cursor, which points past this preview]"
_NARROWER_QUERY_MARKER = "\n… [truncated; rerun the source tool with a narrower query or range]"
_UNAVAILABLE_RESULT_MARKER = "\n… [truncated; full result unavailable. Inspect the prior outcome before repeating this operation.]"
_UNREADABLE_ARTIFACT_MARKER = "\n… [truncated; the full result is retained, but this conversation cannot read it. Inspect the prior outcome before repeating this operation.]"
_RECOVERY_MARKERS = (_ARTIFACT_RESUME_MARKER, _ARTIFACT_CONTINUATION_MARKER, _NARROWER_QUERY_MARKER, _UNAVAILABLE_RESULT_MARKER, _UNREADABLE_ARTIFACT_MARKER)
_OPAQUE_RUN_CHARS = 4_000
_OPAQUE_SAMPLE_CHARS = 200_000


def _looks_like_opaque_blob(content: str) -> bool:
    """True when an oversized result looks like binary/base64, not text."""
    return bool(_rust_bridge.call("budget_looks_opaque", {"content": content[:_OPAQUE_SAMPLE_CHARS]}))


def clamp_tool_result_text(tool_name: str, content: str, tc_id: str = '', conv_id: str = '') -> str:
    """Tool-agnostic hard ceiling on a single tool-result text."""
    if not isinstance(content, str) or len(content) <= _SINGLE_RESULT_HARD_CEILING_CHARS:
        return content
    ceiling = _SINGLE_RESULT_HARD_CEILING_CHARS
    res = _rust_bridge.call("budget_clamp_text", {"tool_name": tool_name, "content": content, "ceiling": ceiling})
    if not res.get("changed"):
        return content
    orig_size = res.get("origSize") or _human_size(len(content))
    ceiling_size = res.get("ceilingSize") or _human_size(ceiling)
    if res.get("isOpaque"):
        logger.error('[HardCeiling] %s result %s exceeded single-result ceiling %s — clamped (tc=%s conv=%s). Investigate: opaque blob in text stream.',
                     tool_name, orig_size, ceiling_size, tc_id or '?', conv_id or '?')
    else:
        logger.info('[HardCeiling] %s returned %s (> %s ceiling) — clamped (tc=%s conv=%s). Text-shaped, so this is an oversized legitimate read, not a blob leak.',
                    tool_name, orig_size, ceiling_size, tc_id or '?', conv_id or '?')
    return str(res["content"])


def budget_tool_result(tool_name: str, content: str, tool_use_id: str = '', conv_id: str = '') -> str:
    """Budget a tool result — persist to disk or pass through."""
    if not isinstance(content, str) or tool_name in _BUDGET_EXEMPT_TOOLS:
        return content
    if len(content) <= TOOL_RESULT_MAX_CHARS.get(tool_name, _DEFAULT_TOOL_RESULT_MAX):
        return content
    return _persist_to_disk(content, tool_name, tool_use_id, conv_id)


def _result_tokens(content: str, model: str) -> int:
    try:
        from lib.token_counter import count_text
        return max(0, int(count_text(content, model=model or "")))
    except Exception as exc:
        logger.debug("[ToolResultV2] token counter fallback: %s", exc)
        return max(1, (len(content) + 3) // 4) if content else 0


def _model_result_tokens(content: str, model: str) -> int:
    from lib.tools.result_envelope import model_text_from_tool_result
    return _result_tokens(model_text_from_tool_result(content), model)


def fits_tool_result_budget(content: str, *, model: str = "") -> bool:
    """Whether producer text reaches the model inline, without an artifact."""
    return _model_result_tokens(content, model) <= TOOL_RESULT_V2_MAX_TOKENS


def _fit_summary(text: str, *, token_budget: int, model: str, marker: str = _SUMMARY_TRUNCATION_MARKER) -> str:
    if _result_tokens(text, model) <= token_budget:
        return text
    low, high, best = 0, len(text), marker
    while low <= high:
        mid = (low + high) // 2
        cand = text[:mid].rstrip() + marker
        if _result_tokens(cand, model) <= token_budget:
            best, low = cand, mid + 1
        else:
            high = mid - 1
    return best


def _candidate_items(content: str) -> tuple[str, list[Any], bool]:
    if len(content) > 1_000_000:
        return content[:12_000], [], True
    res = _rust_bridge.call("budget_candidate_items", {"content": content})
    return str(res["summary"]), list(res["items"]), bool(res["truncated"])


def _normalized_recovery_policy(value: Any) -> str:
    safe_val = value if isinstance(value, (str, type(None), bool, int, float)) else str(value)
    return str(_rust_bridge.call("budget_normalized_policy", {"value": safe_val}))


def _result_policy_token_limit(recovery_policy: str) -> int:
    """Use the current declared-policy ceiling at every result fitting stage."""
    return int(_rust_bridge.call("budget_policy_token_limit", {
        "recovery_policy": recovery_policy,
        "tool_limit": TOOL_RESULT_V2_MAX_TOKENS,
        "source_limit": SOURCE_TOOL_RESULT_V2_MAX_TOKENS,
    }))


def _project_source_args(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, Mapping):
        return None
    out: dict[str, Any] = {}
    for k in ("path", "start_line", "end_line"):
        if k in raw:
            v = raw[k]
            if k == "path" and v is not None and not isinstance(v, (str, int, float, bool)):
                v = str(v)
            elif k in ("start_line", "end_line") and not isinstance(v, (int, bool, type(None))):
                v = None
            out[k] = v
    if "reads" in raw:
        r = raw["reads"]
        out["reads"] = ([_project_source_args(i) if isinstance(i, Mapping) else None for i in r[:20]]
                        if isinstance(r, list) else (None if r is None else "__non_list__"))
    return out


def _bounded_source_arguments(tool_name: str, tool_arguments: Mapping[str, Any] | None) -> dict[str, Any]:
    return dict(_rust_bridge.call("budget_bounded_source_args", {
        "tool_name": tool_name, "tool_arguments": _project_source_args(tool_arguments),
    }))


def _source_recovery(tool_name: str, tool_arguments: Mapping[str, Any] | None):
    from lib.tools.result_envelope import ToolResultRecoveryV2
    return ToolResultRecoveryV2(kind="source", tool=str(tool_name or "source_tool"),
                                arguments=_bounded_source_arguments(tool_name, tool_arguments))


def _canonical_view_facts(value, canonical):
    res = _rust_bridge.call("budget_canonical_view_facts", {
        "value": value, "result_id": canonical.result_id, "execution_status": canonical.execution_status,
        "source_coverage": canonical.source_coverage, "canonical_retention_coverage": canonical.retention_coverage,
    })
    value.clear()
    value.update(res)
    return value


def _render_budget_value(value, canonical=None):
    from lib.tools.result_envelope import _model_projection
    from lib.tools.result_value import TrustedResultText, capture_result
    value['visibleBytes'] = len(_model_projection(value)[0].encode('utf-8'))
    text = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':'))
    if canonical is None and value.get('status') == 'error':
        canonical = capture_result(text, execution_status='error')
    return TrustedResultText(text, canonical=canonical, envelope=True)


def _render_budget_envelope(envelope, finalize_view=None):
    value = envelope.to_dict()
    return _render_budget_value(finalize_view(value) if finalize_view is not None else value)


def _materialize_envelope(*, status: str, summary: str, items: list[Any], artifact_ref: str,
                          truncated: bool, raw_bytes: int, observed_at_ms: int, world_version: str,
                          evidence_id: str, model: str, recovery=None, error=None, failed_execution=False,
                          artifact_content: str = "", token_budget: int = TOOL_RESULT_V2_MAX_TOKENS,
                          finalize_view=None, artifact_reader: bool = True) -> str:
    from lib.tools.result_envelope import ToolResultEnvelopeV2
    from lib.tools.result_value import TrustedResultText
    prefix_resumable = bool(artifact_ref) and artifact_content == summary and not isinstance(artifact_content, TrustedResultText)
    source_retry = recovery is not None and error is None and not failed_execution
    recovery_marker = str(_rust_bridge.call("budget_select_recovery_marker", {
        "has_artifact_ref": bool(artifact_ref), "artifact_reader": bool(artifact_reader),
        "prefix_resumable": bool(prefix_resumable), "source_retry": bool(source_retry),
    }))

    def _resume_cursor(candidate_summary: str) -> str:
        return str(_rust_bridge.call("budget_resume_cursor", {
            "artifact_ref": artifact_ref, "candidate_summary": candidate_summary,
            "recovery_marker": recovery_marker, "artifact_content": artifact_content if prefix_resumable else "",
        }))

    def _render(cand_summary: str, cand_items: list[Any], cand_trunc: bool) -> str:
        vis_status = "partial" if cand_trunc and status == "ok" else status
        return _render_budget_envelope(ToolResultEnvelopeV2(
            status=vis_status, summary=cand_summary, items=tuple(cand_items), artifact_ref=artifact_ref,
            cursor=_resume_cursor(cand_summary), truncated=cand_trunc, raw_bytes=raw_bytes, visible_bytes=0,
            observed_at_ms=observed_at_ms, world_version=world_version, evidence_id=evidence_id,
            recovery=recovery, error=error,
        ), finalize_view)

    if not truncated:
        complete = _render(summary, items, False)
        if _model_result_tokens(complete, model) <= token_budget:
            return complete

    accepted: list[Any] = []
    fitted_summary = _fit_summary(summary, token_budget=max(256, token_budget // 2), model=model, marker=recovery_marker) if items else summary
    truncated = truncated or fitted_summary != summary
    for item in items:
        cand = _render("" if error is not None else fitted_summary, [*accepted, item], truncated)
        if _model_result_tokens(cand, model) > token_budget:
            truncated = True
            break
        accepted.append(item)
    visible = _render(fitted_summary, accepted, truncated or len(accepted) < len(items))
    if fitted_summary == summary and _model_result_tokens(visible, model) <= token_budget:
        return visible

    remaining_items = list(accepted)
    while True:
        low, high, best_visible = 0, len(summary), ""
        if error is not None:
            meta_only = _render("", remaining_items, True)
            if _model_result_tokens(meta_only, model) <= token_budget:
                best_visible = meta_only
        while low <= high:
            mid = (low + high) // 2
            cand_summary = summary if mid == len(summary) else summary[:mid].rstrip() + recovery_marker
            cand = _render(cand_summary, remaining_items, True)
            if _model_result_tokens(cand, model) <= token_budget:
                best_visible, low = cand, mid + 1
            else:
                high = mid - 1
        if best_visible:
            return best_visible
        if remaining_items:
            remaining_items.pop()
            continue
        return _render("Result truncated.", [], True)


def _materialize_file_read_envelope(
    *, status: str, summary: str, items: list[Any], artifact_ref: str, raw_bytes: int,
    observed_at_ms: int, world_version: str, evidence_id: str, model: str,
    max_preview_chars: int | None = None, recovery=None, error=None, failed_execution=False,
    token_budget: int = TOOL_RESULT_V2_MAX_TOKENS, finalize_view=None,
) -> str:
    """Fit the file preview window, then share preview space max-min fairly."""
    from lib.tools.result_envelope import ToolResultEnvelopeV2
    source_items = [dict(item) for item in items if isinstance(item, dict)][:64]
    fitted_summary = _fit_summary(summary, token_budget=768, model=model)

    def _render(preview_cap: int, *, path_limit: int, include_details: bool) -> str:
        visible_items = _rust_bridge.call("budget_file_read_items", {
            "source_items": source_items, "preview_cap": max(0, preview_cap),
            "path_limit": path_limit, "include_details": include_details,
        })
        return _render_budget_envelope(ToolResultEnvelopeV2(
            status=status, summary=fitted_summary, items=tuple(visible_items), artifact_ref=artifact_ref,
            cursor="0" if artifact_ref else "", truncated=True, raw_bytes=raw_bytes, visible_bytes=0,
            observed_at_ms=observed_at_ms, world_version=world_version, evidence_id=evidence_id,
            recovery=recovery, error=error,
        ), finalize_view)

    path_limit, include_details = 384, True
    minimal = _render(0, path_limit=path_limit, include_details=include_details)
    if _model_result_tokens(minimal, model) > token_budget:
        path_limit, include_details = 160, False
        minimal = _render(0, path_limit=path_limit, include_details=include_details)
    if _model_result_tokens(minimal, model) > token_budget:
        fitted_summary, path_limit, include_details = _fit_summary(summary, token_budget=128, model=model), 48, False
        minimal = _render(0, path_limit=path_limit, include_details=include_details)
    if _model_result_tokens(minimal, model) > token_budget:
        fitted_summary = ("File diagnostics reduced; follow the original error's recovery advice."
                          if error is not None or failed_execution else "Batch read result; re-read named files as needed.")
        path_limit, include_details = 24, False
        minimal = _render(0, path_limit=path_limit, include_details=include_details)

    high = max((len(str(item.get("preview") or "")) for item in source_items), default=0)
    if max_preview_chars is not None:
        high = min(high, max(0, int(max_preview_chars)))
    if high <= 0:
        return minimal
    best, low = minimal, 1
    while low <= high:
        mid = (low + high) // 2
        cand = _render(mid, path_limit=path_limit, include_details=include_details)
        if _model_result_tokens(cand, model) <= token_budget:
            best, low = cand, mid + 1
        else:
            high = mid - 1
    return best


def _store_tool_result_artifact(content: str, *, user_id: int, observed_at_ms: int) -> str:
    if int(user_id or 0) <= 0:
        return ""
    try:
        from lib.tool_results.tool_result_artifacts import ToolResultArtifactRepository
        from lib.tools.result_value import TrustedResultText, persist_result
        effective_now = int(observed_at_ms or 0)
        if isinstance(content, TrustedResultText) and content.canonical is not None:
            return persist_result(content.canonical, user_id=user_id, now_ms=effective_now)
        res = ToolResultArtifactRepository().put(user_id=int(user_id), content=content,
                                                 now_ms=effective_now if effective_now > 0 else None)
        return str((res or {}).get("artifactRef") or "")
    except Exception as exc:
        logger.warning("[ToolResultV2] artifact persistence failed (%s)", type(exc).__name__)
        return ""


def _replay_ref_note(sources, *, limit: int = 4) -> str:
    return str(_rust_bridge.call("budget_replay_ref_note", {
        "sources": [s for s in (sources or []) if isinstance(s, str)], "limit": limit,
    }))


def _reconcile_existing_result(content, *, user_id, source_coverage=None):
    from lib.tools.result_value import CapturedToolResult, capture_result, TrustedResultText
    if not isinstance(content.canonical, CapturedToolResult) and source_coverage is None:
        return content, False
    canonical = capture_result(content, source_coverage=source_coverage)
    old = json.loads(content)
    decision = _rust_bridge.call("budget_reconcile_decision", {
        "old": old, "canonical_exec_status": canonical.execution_status,
        "canonical_result_id": canonical.result_id, "canonical_source_coverage": canonical.source_coverage,
        "canonical_retention_coverage": canonical.retention_coverage,
        "canonical_requires_reference": bool(canonical.requires_reference()),
        "canonical_changed": canonical is not content.canonical,
    })
    attempted = bool(decision.get("attempted"))
    if not decision.get("needsUpdate"):
        return content, attempted
    value = dict(decision["value"])
    if attempted:
        ref = _store_tool_result_artifact(
            TrustedResultText(content, canonical=canonical, envelope=True),
            user_id=user_id, observed_at_ms=int(decision.get("observedAtMs") or 0))
        value = dict(_rust_bridge.call("budget_reconcile_apply_ref", {
            "value": value, "reference": ref, "canonical_retention_coverage": canonical.retention_coverage,
        }))
    if value == old and canonical is content.canonical:
        return content, attempted
    return _render_budget_value(value, canonical), attempted


def budget_tool_result_v2(tool_name, content, *, user_id, **kwargs):
    from lib.tools.result_value import capture_result, TrustedResultText, persist_result
    from lib.tools.result_envelope import ToolResultProgramInputV2, tool_result_error, with_program_input
    program_input_issued = 'program_input' in kwargs
    program_input = kwargs.pop('program_input', None)
    if isinstance(content, TrustedResultText) and content.envelope:
        if program_input_issued:
            content = with_program_input(content, program_input)
        metadata = kwargs.get('producer_metadata') or {}
        content, retention_attempted = _reconcile_existing_result(
            content, user_id=user_id,
            source_coverage='partial' if metadata.get('truncated') else metadata.get('sourceCoverage'))
        policy = _normalized_recovery_policy(kwargs.get('recovery_policy', 'artifact'))
        limit = _result_policy_token_limit(policy)
        if _model_result_tokens(content, kwargs.get('model', '')) <= limit:
            return content
        old = json.loads(content)
        canonical = capture_result(content)
        artifact_ref = old.get('artifactRef', '')
        retention = old.get('retentionCoverage', canonical.retention_coverage)
        summary = old.get('summary', '')
        if not artifact_ref:
            if policy == 'artifact' and not retention_attempted:
                artifact_ref = _store_tool_result_artifact(content, user_id=user_id, observed_at_ms=int(old.get('observedAtMs') or 0))
            if not artifact_ref:
                retention = 'unavailable'
                if not retention_attempted:
                    summary = '[Canonical retention unavailable.]\n' + summary
        retained_error = tool_result_error(content)
        failed_execution = canonical.execution_status != 'ok' or old.get('status') == 'error'

        def finalize_view(value):
            return dict(_rust_bridge.call("budget_finalize_existing_v2", {
                "value": value, "old": old, "failed_execution": bool(failed_execution),
                "retention": retention, "artifact_ref": artifact_ref,
                "canonical_exec_status": canonical.execution_status, "canonical_result_id": canonical.result_id,
                "canonical_source_coverage": canonical.source_coverage, "canonical_retention_coverage": canonical.retention_coverage,
            }))

        view = _materialize_envelope(
            status='partial' if old.get('status') == 'error' and retained_error is None else old.get('status', 'partial'),
            summary=summary, items=old.get('items', []), artifact_ref=artifact_ref, truncated=True,
            raw_bytes=old.get('rawBytes', 0), observed_at_ms=old.get('observedAtMs', 0),
            world_version=old.get('worldVersion', ''), evidence_id=old.get('evidenceId', ''),
            model=kwargs.get('model', ''), token_budget=limit, error=retained_error,
            failed_execution=failed_execution, finalize_view=finalize_view,
            artifact_reader=kwargs.get('artifact_reader', True))
        if artifact_ref and canonical.artifact_ref:
            from dataclasses import replace
            from lib.tools.result_value import ResultPart
            canonical = replace(canonical, parts=(ResultPart('artifact', reference=artifact_ref),), children=())
        return TrustedResultText(view, canonical=canonical, envelope=True)

    meta = kwargs.get('producer_metadata') or {}
    canonical = capture_result(content, source_coverage='partial' if meta.get('truncated') else meta.get('sourceCoverage'))
    if isinstance(content, dict) and (content.get('__screenshot__') or content.get('__batch_images__')):
        return content
    source = TrustedResultText(content if isinstance(content, str) and not hasattr(content, 'document_text') else canonical.text(), canonical=canonical)
    from lib.tools.result_surfaces import project_model_source
    projected_source = project_model_source(tool_name, source)
    projection_changed = projected_source is not source
    source = TrustedResultText(projected_source, canonical=canonical)
    hidden_source = not canonical.private_children and canonical.source_omitted is True
    retain_formatted = int(user_id or 0) > 0 and not canonical.private_children and (
        canonical.projection_normalized or projection_changed or len(canonical.parts) > 1)
    retention_attempted = canonical.requires_reference() or hidden_source or bool(meta.get('truncated')) or retain_formatted
    retained_ref = ''
    if retention_attempted:
        try:
            retained_ref = persist_result(canonical, user_id=user_id)
        except Exception as exc:
            logger.warning('[ToolResultV2] canonical retention unavailable (%s)', type(exc).__name__)
    failed_execution = canonical.execution_status != 'ok'
    error = tool_result_error(content) if failed_execution and isinstance(content, TrustedResultText) else None

    def finalize_view(value):
        pi = program_input.to_dict() if isinstance(program_input, ToolResultProgramInputV2) else None
        return dict(_rust_bridge.call("budget_finalize_fresh_v2", {
            "value": value, "retention_attempted": bool(retention_attempted), "retained_ref": retained_ref,
            "hidden_source": bool(hidden_source), "artifact_reader": bool(kwargs.get("artifact_reader", True)),
            "failed_execution": bool(failed_execution), "program_input": pi,
            "canonical_exec_status": canonical.execution_status, "canonical_result_id": canonical.result_id,
            "canonical_source_coverage": canonical.source_coverage, "canonical_retention_coverage": canonical.retention_coverage,
        }))

    view = _budget_tool_result_view_v2(
        tool_name, source, user_id=user_id, error=error, failed_execution=failed_execution,
        retained_ref=retained_ref, retention_attempted=retention_attempted, finalize_view=finalize_view, **kwargs)
    if canonical.artifact_ref:
        from dataclasses import replace
        from lib.tools.result_value import ResultPart
        canonical = replace(canonical, parts=(ResultPart('artifact', reference=canonical.artifact_ref),), children=())
    return TrustedResultText(view, canonical=canonical, envelope=True)


def _budget_tool_result_view_v2(
    tool_name: str, content: str, *, user_id: int, model: str = "", observed_at_ms: int = 0,
    world_version: str = "", tool_arguments: dict[str, Any] | None = None,
    projection_items: list[Any] | None = None, producer_metadata: Mapping[str, Any] | None = None,
    recovery_policy: str = "artifact", error=None, failed_execution: bool = False,
    retained_ref: str = '', retention_attempted: bool = False, finalize_view=None,
    artifact_reader: bool = True, source_retry_safe: bool = False,
) -> str:
    """Return one bounded envelope under the tool's declared recovery policy."""
    recovery_policy = _normalized_recovery_policy(recovery_policy)
    token_budget = _result_policy_token_limit(recovery_policy)
    if isinstance(content, dict) and content.get('__screenshot__'):
        content = str(_rust_bridge.call("budget_screenshot_fallback", {"content": {
            "_text_fallback": content.get("_text_fallback"),
            "_modelReplaySources": [s for s in (content.get("_modelReplaySources") or []) if isinstance(s, str)],
        }}))
    if not isinstance(content, str):
        content = json.dumps(content, ensure_ascii=False, default=str)
    existing = None
    if len(content) < 100_000:
        try:
            existing = json.loads(content)
        except (TypeError, ValueError):
            pass
    from lib.tools.result_value import TrustedResultText
    if (isinstance(content, TrustedResultText) and content.envelope and isinstance(existing, dict)
            and existing.get("contractVersion") == "tofu.tool-result/v2"
            and _model_result_tokens(content, model) <= token_budget):
        return content
    raw = content.encode("utf-8", errors="replace")
    evidence_id = str(_rust_bridge.call("budget_evidence_id", {"content": content}))
    exceeds_inline_budget = _result_tokens(content, model) > token_budget
    preserve_file_identities = False
    summary, items, structurally_truncated = _candidate_items(content)
    if error is not None and _rust_bridge.call("budget_is_compact_error_item", {"items": items}):
        summary, items = error.message or error.code, []
    if not exceeds_inline_budget:
        from lib.tools.result_envelope import ToolResultEnvelopeV2
        inline_probe = _render_budget_envelope(ToolResultEnvelopeV2(
            status="error" if error is not None else "ok", error=error, summary=summary,
            items=tuple(items), artifact_ref=retained_ref, raw_bytes=len(raw),
            observed_at_ms=max(0, int(observed_at_ms or 0)), world_version=str(world_version or ""),
            evidence_id=evidence_id,
        ), finalize_view)
        exceeds_inline_budget = _model_result_tokens(inline_probe, model) > token_budget
    if tool_name == "read_files" and exceeds_inline_budget:
        from lib.tools.result_projection import normalize_file_read_projection_items
        file_items = normalize_file_read_projection_items(projection_items, tool_arguments)
        if len(file_items) > (0 if recovery_policy == "source" else 1):
            items = file_items
            summary = str(_rust_bridge.call("budget_file_read_summary", {
                "count": len(file_items), "failed_execution": bool(failed_execution),
                "recovery_policy": recovery_policy, "artifact_reader": bool(artifact_reader), "unavailable": False,
            }))
            structurally_truncated = preserve_file_identities = True
    cls = _rust_bridge.call("budget_classify_view_v2", {
        "producer_metadata": ({"truncated": producer_metadata.get("truncated"), "status": producer_metadata.get("status")}
                              if isinstance(producer_metadata, Mapping) else None),
        "exceeds_inline_budget": bool(exceeds_inline_budget), "structurally_truncated": bool(structurally_truncated),
        "recovery_policy": recovery_policy, "artifact_reader": bool(artifact_reader),
        "source_retry_safe": bool(source_retry_safe), "failed_execution": bool(failed_execution),
        "retention_attempted": bool(retention_attempted), "retained_ref": retained_ref,
        "preserve_file_identities": bool(preserve_file_identities), "items_count": len(items), "summary": summary,
    })
    needs_recovery = bool(cls["needsRecovery"])
    artifact_ref = _store_tool_result_artifact(content, user_id=user_id, observed_at_ms=observed_at_ms) if cls["shouldStoreArtifact"] else retained_ref
    recovery = _source_recovery(tool_name, tool_arguments) if cls["needsSourceRecovery"] else None
    if needs_recovery and not artifact_ref and recovery is None:
        summary = str(cls["unavailableSummary"])
    common = dict(
        summary=summary, items=items, artifact_ref=artifact_ref, raw_bytes=len(raw),
        observed_at_ms=max(0, int(observed_at_ms or 0)), world_version=str(world_version or ""),
        evidence_id=evidence_id, model=model, recovery=recovery, error=error,
        failed_execution=failed_execution, token_budget=token_budget, finalize_view=finalize_view,
    )
    if preserve_file_identities:
        return _materialize_file_read_envelope(status="error" if error is not None else "partial", **common)
    return _materialize_envelope(
        status="error" if error is not None else "partial" if needs_recovery else "ok",
        truncated=needs_recovery, artifact_content=content, artifact_reader=artifact_reader, **common)


def enforce_round_aggregate_budget(tool_results: dict[str, tuple[str, str, str]], conv_id: str = '') -> dict[str, tuple[str, str, str]]:
    """Enforce per-round aggregate budget on tool results."""
    entries = [
        {"tcId": tc_id, "isStr": isinstance(c, str), "len": len(c) if isinstance(c, str) else 0,
         "toolName": tn, "alreadyPersisted": isinstance(c, str) and c.startswith('[Persisted to:')}
        for tc_id, (c, tn, _) in tool_results.items()
    ]
    plan = _rust_bridge.call("budget_plan_round_aggregate", {
        "entries": entries, "max_round_chars": int(MAX_ROUND_TOOL_RESULTS_CHARS),
        "exempt_tools": list(_BUDGET_EXEMPT_TOOLS), "exempt_limit_chars": int(SOURCE_TOOL_RESULT_V2_MAX_TOKENS * 2 * 4),
    })
    if not plan["exceeded"]:
        return tool_results
    total_chars = int(plan["totalChars"])
    logger.info('[AggregateBudget] Round total %s exceeds budget %s, persisting largest results',
                _human_size(total_chars), _human_size(MAX_ROUND_TOOL_RESULTS_CHARS))
    for is_exempt, order in ((False, plan["nonExemptOrder"]), (True, plan["exemptOrder"])):
        for tc_id in order:
            if not is_exempt and total_chars <= MAX_ROUND_TOOL_RESULTS_CHARS:
                break
            content, tool_name, tool_use_id = tool_results[tc_id]
            persisted = _persist_to_disk(content, tool_name, tool_use_id, conv_id)
            saved = len(content) - len(persisted)
            total_chars -= saved
            tool_results[tc_id] = (persisted, tool_name, tool_use_id)
            logger.info('[AggregateBudget] Persisted %s%s result (%s saved), new total %s',
                        'exempt ' if is_exempt else '', tool_name, _human_size(saved), _human_size(total_chars))
    return tool_results


@dataclass(frozen=True)
class _RoundResultFit:
    token_limit: int
    minimum: str
    render: Callable[[int], str]


def _prepare_round_result_fit(content: str, tool_name: str, *, user_id: int, model: str,
                              observed_at_ms: int, declared: Mapping[str, Any],
                              retention_attempted: bool, require_retention: bool) -> _RoundResultFit | None:
    from lib.tools.result_value import CapturedToolResult, TrustedResultText
    from lib.tools.result_envelope import tool_result_error, ToolResultProgramInputV2, ToolResultRecoveryV2
    from lib.tools.result_projection import is_file_read_projection, normalize_file_read_projection_items

    trusted_envelope = isinstance(content, TrustedResultText) and content.envelope
    value: dict[str, Any] = {}
    if trusted_envelope:
        try:
            parsed = json.loads(content)
            if isinstance(parsed, dict):
                value = parsed
        except (TypeError, ValueError):
            pass
    canonical = getattr(content, 'canonical', None)
    canonical = canonical if isinstance(canonical, CapturedToolResult) else None
    declared_clean = {k: (dict(v) if isinstance(v, Mapping) else v) for k, v in declared.items()
                      if k in ("policy", "artifactReader", "sourceRetrySafe")}
    if isinstance(declared.get("arguments"), Mapping):
        declared_clean["arguments"] = _project_source_args(declared.get("arguments"))
    content_ev_id = str(_rust_bridge.call("budget_evidence_id", {"content": content}))
    plan = _rust_bridge.call("budget_prepare_round_fit", {
        "value": value, "content_utf8_len": len(content.encode("utf-8")),
        "content_evidence_id": content_ev_id, "content_str": "" if trusted_envelope else content,
        "declared": declared_clean, "canonical_exec_status": canonical.execution_status if canonical is not None else None,
        "trusted_envelope": trusted_envelope, "observed_at_ms": int(observed_at_ms or 0),
    })
    failed_execution = bool(plan["failedExecution"])
    retained_error = tool_result_error(content) if failed_execution else tool_result_error(value)
    existing_recovery = plan["existingRecovery"]
    supplied_error_recovery = None
    if failed_execution and existing_recovery:
        try:
            supplied_error_recovery = ToolResultRecoveryV2(**existing_recovery)
        except (TypeError, ValueError):
            return None
    recovery_policy, artifact_reader = str(plan["recoveryPolicy"]), bool(plan["artifactReader"])
    source_arguments = declared.get("arguments")
    if not isinstance(source_arguments, Mapping):
        source_arguments = existing_recovery.get("arguments")
    if not isinstance(source_arguments, Mapping):
        source_arguments = {}
    artifact_ref = str(plan["existingArtifactRef"])
    if not artifact_ref and recovery_policy == "artifact" and not retention_attempted:
        artifact_ref = _store_tool_result_artifact(content, user_id=user_id, observed_at_ms=observed_at_ms)
    if require_retention and not artifact_ref:
        return None
    recovery = _source_recovery(tool_name, source_arguments) if plan["wantsSourceRecovery"] else supplied_error_recovery
    evidence_id, raw_bytes, resolved_obs_ms, source_world_version = (
        str(plan["evidenceId"]), int(plan["rawBytes"]), int(plan["observedAtMs"]), str(plan["worldVersion"]))
    reduced_summary = str(_rust_bridge.call("budget_round_fit_reduced_summary", {
        "base_summary": str(plan["baseSummary"]), "has_artifact_ref": bool(artifact_ref),
        "has_recovery": recovery is not None, "failed_execution": failed_execution, "recovery_policy": recovery_policy,
    }))
    source_items = value.get("items")
    if not failed_execution and recovery_policy == "source" and tool_name == "read_files" and not is_file_read_projection(source_items):
        source_items = normalize_file_read_projection_items(None, source_arguments)
    result_limit = int(plan["resultLimit"])
    reduced_status = "error" if retained_error is not None else "partial"
    program_input = ToolResultProgramInputV2.from_dict(value.get('programInput'))
    pi_dict = program_input.to_dict() if program_input is not None else None
    canon_payload = ({"resultId": canonical.result_id, "executionStatus": canonical.execution_status,
                      "sourceCoverage": canonical.source_coverage, "retentionCoverage": canonical.retention_coverage}
                     if canonical is not None else None)

    def finalize_view(reduced_value):
        return dict(_rust_bridge.call("budget_finalize_round_fit_view", {
            "reduced_value": reduced_value,
            "source_value": {k: value[k] for k in ('resultId', 'executionStatus', 'sourceCoverage', 'retentionCoverage') if k in value},
            "program_input": pi_dict, "has_artifact_ref": bool(artifact_ref),
            "failed_execution": failed_execution, "canonical": canon_payload,
        }))

    minimum_summary = "" if artifact_ref or recovery is not None or retained_error is not None else _UNAVAILABLE_RESULT_MARKER

    def render(result_budget: int, *, minimum: bool = False) -> str:
        summary = minimum_summary if minimum else reduced_summary
        common = dict(
            status=reduced_status, summary=summary, artifact_ref=artifact_ref, raw_bytes=raw_bytes,
            observed_at_ms=resolved_obs_ms, world_version=source_world_version, evidence_id=evidence_id,
            model=model, recovery=recovery, error=retained_error, failed_execution=failed_execution,
            token_budget=result_budget, finalize_view=finalize_view,
        )
        if is_file_read_projection(source_items):
            reduced = _materialize_file_read_envelope(items=list(source_items), max_preview_chars=0 if minimum else None, **common)
        else:
            reduced = _materialize_envelope(
                items=(source_items or []) if not minimum or retained_error is not None else [], truncated=True,
                artifact_content="" if isinstance(content, TrustedResultText) else content,
                artifact_reader=artifact_reader, **common)
        return TrustedResultText(reduced, canonical=content.canonical, envelope=True) if isinstance(content, TrustedResultText) else reduced

    minimum_budget = 1 if is_file_read_projection(source_items) else max(1, result_limit)
    return _RoundResultFit(result_limit, render(minimum_budget, minimum=True), render)


def _allocate_round_allowances(demands: Mapping[str, int], minimums: Mapping[str, int], limit: int) -> dict[str, int]:
    res = _rust_bridge.call("budget_allocate_round", {
        "demands": {k: int(v) for k, v in demands.items()},
        "minimums": {k: int(v) for k, v in minimums.items()},
        "limit": int(limit),
    })
    return {k: int(v) for k, v in res.items()}


def enforce_round_aggregate_budget_v2(
    tool_results: dict[str, tuple[str, str, str]], *, user_id: int, model: str = "",
    observed_at_ms: int = 0, recovery_by_call_id: Mapping[str, Mapping[str, Any]] | None = None,
    token_budget: int | None = None, require_retention: bool = False,
) -> dict[str, tuple[str, str, str]]:
    """Reduce a batch without growing facts or changing execution outcomes."""
    limit = ROUND_TOOL_RESULT_V2_MAX_TOKENS if token_budget is None else max(1, int(token_budget))
    from lib.tools.result_value import TrustedResultText
    retention_attempted = set()
    for tc_id, (content, tool_name, tool_use_id) in tool_results.items():
        if isinstance(content, TrustedResultText) and content.envelope:
            content, attempted = _reconcile_existing_result(content, user_id=user_id)
            tool_results[tc_id] = (content, tool_name, tool_use_id)
            if attempted:
                retention_attempted.add(tc_id)
    original_costs = {k: _model_result_tokens(row[0], model) for k, row in tool_results.items() if isinstance(row[0], str)}
    if sum(original_costs.values()) <= limit:
        return tool_results

    demands, minimums = dict(original_costs), dict.fromkeys(original_costs, 0)
    prepared: dict[str, _RoundResultFit | None] = {}
    while True:
        allowances = _allocate_round_allowances(demands, minimums, limit)
        pending = sorted(k for k in original_costs if k not in prepared and allowances[k] < original_costs[k])
        if not pending:
            break
        for key in pending:
            content, tool_name, _ = tool_results[key]
            fit = _prepare_round_result_fit(
                content, tool_name, user_id=user_id, model=model, observed_at_ms=observed_at_ms,
                declared=(recovery_by_call_id or {}).get(key) or {},
                retention_attempted=key in retention_attempted, require_retention=require_retention)
            floor = _model_result_tokens(fit.minimum, model) if fit is not None else original_costs[key]
            if floor >= original_costs[key]:
                prepared[key], minimums[key], demands[key] = None, original_costs[key], original_costs[key]
            else:
                prepared[key], minimums[key] = fit, floor
                demands[key] = max(floor, min(original_costs[key], fit.token_limit))

    def select(key: str, allowance: int) -> tuple[str, int]:
        original, fit = tool_results[key][0], prepared.get(key)
        if allowance >= original_costs[key] or fit is None:
            return original, original_costs[key]
        if allowance > minimums[key]:
            cand = fit.render(min(allowance, fit.token_limit))
            cost = _model_result_tokens(cand, model)
            if cost <= allowance and cost < original_costs[key]:
                return cand, cost
        return fit.minimum, minimums[key]

    selected = {k: select(k, a) for k, a in allowances.items()}
    remaining = max(0, limit - sum(cost for _, cost in selected.values()))
    reclaim_keys = _rust_bridge.call("budget_reclaim_order", {
        "prepared_keys": list(prepared.keys()),
        "selected_costs": {k: int(v[1]) for k, v in selected.items()},
        "minimums": {k: int(v) for k, v in minimums.items()},
    })
    for key in reclaim_keys:
        if remaining <= 0:
            break
        fit = prepared[key]
        if fit is None:
            continue
        prev = selected[key][1]
        allowance = min(original_costs[key], max(minimums[key], fit.token_limit), prev + remaining)
        if allowance <= prev:
            continue
        cand, cost = select(key, allowance)
        if prev < cost <= allowance:
            selected[key] = cand, cost
            remaining -= cost - prev
    for key, (cand, cost) in selected.items():
        if cost < original_costs[key]:
            _, tool_name, tool_use_id = tool_results[key]
            tool_results[key] = cand, tool_name, tool_use_id
    return tool_results


def mark_empty_result(tool_name: str, content: str) -> str:
    """Replace empty/whitespace-only tool results with a descriptive marker."""
    if not isinstance(content, str):
        return content
    marked = str(_rust_bridge.call("budget_mark_empty", {"tool_name": tool_name, "content": content}))
    # Keep the producer's TrustedResultText identity (canonical evidence,
    # envelope flag) when the Rust owner reports no change.
    return content if marked == content else marked
