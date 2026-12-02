"""Best-effort context/tool telemetry (pure-Rust backed validation & metrics)."""

from __future__ import annotations

import hashlib
import json
import threading
from dataclasses import dataclass
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

_MAX_ROUND_SNAPSHOTS = 512
PROMPT_PROFILE_EVIDENCE_VERSION = 'tofu.prompt-profile/v1'
TOOL_SCHEMA_EVIDENCE_KEY = '_tool_schema_evidence'
_CONTENT_TOKENS_KEY = 'context-telemetry-content-tokens'
_MCP_SEARCH_COUNTS_LOCK = threading.Lock()


@dataclass(slots=True)
class _ToolSchemaEvidence:
    """Opaque call-local proof; JSON callers cannot forge this sidecar."""

    source_tools: list[Any]
    model: str
    token_count: int
    source_fingerprint: str = ''


def _json_text(value: Any) -> str:
    try:
        return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':'))
    except (TypeError, ValueError) as exc:
        logger.debug('[ContextTelemetry] JSON serialization fallback: %s', exc)
        return str(value)


def _count_text(value: Any, *, model: str = '') -> int:
    return _counted_text(value, model=model)[0]


def _counted_text(value: Any, *, model: str = '') -> tuple[int, bool]:
    text = value if isinstance(value, str) else _json_text(value)
    if not text:
        return 0, True
    try:
        from lib.token_counter import count_text
        return max(0, int(count_text(text, model=model, reusable=True))), True
    except Exception as exc:
        logger.debug('[ContextTelemetry] token count fallback: %s', exc)
        est = int(_rust_call('ctx_tel.estimate_tokens_cjk', {'text': text}, sanitize=True, strict=False))
        return est, False


def _content_tokens(message: dict, *, model: str = '') -> int:
    from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
    if not is_settled(message):
        return _count_text(message.get('content'), model=model)
    key = (_CONTENT_TOKENS_KEY, model)
    held = memo_get(message, key)
    if held is None:
        held, exact = _counted_text(message.get('content'), model=model)
        if exact:
            memo_put(message, key, held)
    return held


def tool_schema_tokens(tools: Any, *, model: str = '') -> int:
    return _count_text(tools or [], model=model) if tools else 0


def _precomputed_nonnegative_int(value: Any) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return None
    return value


def validated_tool_schema_token_count(tools: Any, value: Any) -> int | None:
    """Validate same-call/turn schema evidence; a nonempty surface cannot be 0."""
    return _rust_call(
        'ctx_tel.validated_tool_schema_token_count',
        {'tools_nonempty': bool(tools), 'value': value if isinstance(value, (int, bool, float, str, type(None))) else None},
        sanitize=True,
        strict=False,
    )


def _validated_schema_fingerprint(value: Any) -> str:
    return str(
        _rust_call(
            'ctx_tel.validated_schema_fingerprint',
            {'value': value if isinstance(value, str) else None},
            sanitize=True,
            strict=False,
        )
    )


def build_tool_schema_evidence(
    tools: Any,
    value: Any,
    *,
    model: str,
    source_fingerprint: Any = None,
) -> Any:
    schema_tokens = validated_tool_schema_token_count(tools, value)
    if not isinstance(tools, list) or not tools or schema_tokens is None:
        return None
    return _ToolSchemaEvidence(
        source_tools=tools,
        model=str(model or ''),
        token_count=schema_tokens,
        source_fingerprint=_validated_schema_fingerprint(source_fingerprint),
    )


def _schema_evidence_matches_final_tools(evidence: Any, final_tools: Any) -> bool:
    if not isinstance(evidence, _ToolSchemaEvidence):
        return False
    source_tools = evidence.source_tools
    if not isinstance(final_tools, list) or len(source_tools) != len(final_tools):
        return False
    return all(final is source or final == source for source, final in zip(source_tools, final_tools))


def reusable_tool_schema_metrics(
    evidence: Any,
    final_tools: Any,
    *,
    model: str,
) -> tuple[int | None, str | None]:
    if not _schema_evidence_matches_final_tools(evidence, final_tools):
        return None, None
    token_count = (
        validated_tool_schema_token_count(final_tools, evidence.token_count)
        if evidence.model == str(model or '') else None
    )
    fingerprint = _validated_schema_fingerprint(evidence.source_fingerprint) or None
    return token_count, fingerprint


def reusable_tool_schema_token_count(
    evidence: Any,
    final_tools: Any,
    *,
    model: str,
) -> int | None:
    return reusable_tool_schema_metrics(evidence, final_tools, model=model)[0]


def record_tool_schema_fingerprint(evidence: Any, final_tools: Any, value: Any) -> bool:
    fingerprint = _validated_schema_fingerprint(value)
    if not fingerprint or not _schema_evidence_matches_final_tools(evidence, final_tools):
        return False
    evidence.source_fingerprint = fingerprint
    return True


def tool_schema_fingerprint_from_evidence(evidence: Any) -> str | None:
    if not isinstance(evidence, _ToolSchemaEvidence):
        return None
    return _validated_schema_fingerprint(evidence.source_fingerprint) or None


def tool_result_tokens(
    messages: Any,
    *,
    model: str = '',
    reusable_text_token_counts_by_identity: Any = None,
) -> int:
    if not isinstance(messages, list):
        return 0
    reusable_counts = (
        reusable_text_token_counts_by_identity
        if isinstance(reusable_text_token_counts_by_identity, dict)
        else {}
    )
    total = 0
    for message in messages:
        if not isinstance(message, dict) or message.get('role') != 'tool':
            continue
        content = message.get('content')
        reused = (
            _precomputed_nonnegative_int(reusable_counts.get(id(content)))
            if isinstance(content, str) else None
        )
        total += reused if reused is not None else _content_tokens(message, model=model)
    return total


def raw_tool_result_tokens(task: dict, *, model: str = '') -> int:
    total = 0
    seen: set[str] = set()
    for round_entry in task.get('toolRounds') or ():
        if not isinstance(round_entry, dict):
            continue
        identity = str(round_entry.get('toolCallId') or id(round_entry))
        if identity in seen:
            continue
        seen.add(identity)
        reported = round_entry.get('rawToolTokens')
        if reported is not None:
            try:
                total += max(0, int(reported or 0))
                continue
            except (TypeError, ValueError) as exc:
                logger.debug('[ContextTelemetry] invalid rawToolTokens ignored: %s', exc)
        content = (round_entry.get('rawToolContent')
                   if round_entry.get('rawToolContent') is not None
                   else round_entry.get('toolContent'))
        total += _count_text(content or '', model=model)
    return total


def stable_prefix_tokens(messages: Any, *, model: str = '') -> int:
    if not isinstance(messages, list):
        return 0
    total = 0
    for message in messages:
        if not isinstance(message, dict):
            continue
        if message.get('role') not in ('system', 'developer'):
            break
        total += _content_tokens(message, model=model)
    return total


def prefix_fingerprint(messages: Any) -> str:
    try:
        from lib.tasks_pkg.wire_fingerprint import static_prefix_hash
        return str(static_prefix_hash(messages or []))
    except Exception as exc:
        logger.debug('[ContextTelemetry] canonical prefix hash fallback: %s', exc)
        return hashlib.sha256(_json_text(messages or []).encode('utf-8')).hexdigest()[:24]


def build_prompt_profile_evidence(
    *, requested_profile: str, resolved_profile: str, content: str,
    model: str, status: str, reason: str = '',
) -> dict:
    """Build bounded proof of the static prompt contract used by a request."""
    prompt = str(content or '') if status == 'applied' else ''
    tok_count = _count_text(prompt, model=model) if prompt else 0
    return dict(
        _rust_call(
            'ctx_tel.build_prompt_profile_evidence',
            {
                'requested_profile': str(requested_profile or ''),
                'resolved_profile': str(resolved_profile or ''),
                'content': prompt,
                'model': str(model or ''),
                'status': str(status or ''),
                'reason': str(reason or ''),
                'token_count': int(tok_count),
            },
            sanitize=True,
            strict=False,
        )
    )


def prompt_profile_evidence_matches(
    evidence: Any, *, expected_profile: str, model: str = '',
) -> bool:
    """Return whether bounded evidence proves one applied prompt profile."""
    if not isinstance(evidence, dict):
        return False
    return bool(
        _rust_call(
            'ctx_tel.prompt_profile_evidence_matches',
            {
                'evidence': evidence,
                'expected_profile': str(expected_profile or ''),
                'model': str(model or ''),
            },
            sanitize=True,
            strict=False,
        )
    )


def capture_round_context(
    task: dict,
    messages: list,
    tools: Any,
    *,
    round_num: int,
    model: str,
    precomputed_tool_schema_tokens: Any = None,
    reusable_text_token_counts_by_identity: Any = None,
) -> dict:
    schema_tokens = validated_tool_schema_token_count(tools, precomputed_tool_schema_tokens)
    snapshot = {
        'round': int(round_num) + 1,
        'stablePrefixTokens': stable_prefix_tokens(messages, model=model),
        'toolSchemaTokens': (
            schema_tokens if schema_tokens is not None
            else tool_schema_tokens(tools, model=model)),
        'rawToolResultTokens': raw_tool_result_tokens(task, model=model),
        'modelToolResultTokens': tool_result_tokens(
            messages,
            model=model,
            reusable_text_token_counts_by_identity=reusable_text_token_counts_by_identity,
        ),
        'prefixFingerprint': prefix_fingerprint(messages),
    }
    prompt_profile = task.get('_promptProfileV1')
    if isinstance(prompt_profile, dict):
        snapshot['promptProfile'] = dict(prompt_profile)
    rows = task.setdefault('_contextTelemetryRounds', [])
    if isinstance(rows, list):
        rows.append(snapshot)
        if len(rows) > _MAX_ROUND_SNAPSHOTS:
            del rows[:-_MAX_ROUND_SNAPSHOTS]
    return snapshot


def stamp_tool_exposure(task: dict, *, mode: str, available: int,
                        exposed: int, routed_keys: list[str] | None = None,
                        omitted_keys: list[str] | None = None) -> None:
    task['_toolExposureTelemetry'] = {
        'mode': mode,
        'availableTools': max(0, int(available or 0)),
        'exposedTools': max(0, int(exposed or 0)),
        'routedKeys': list(routed_keys or []),
        'omittedKeys': list(omitted_keys or []),
    }


def record_compaction_event(task: dict | None, *, trigger: str,
                            reason: str = '', tokens_before: int = 0,
                            tokens_after: int = 0, archive_id: Any = None,
                            evidence_retained: list[str] | None = None,
                            evidence_lost: list[str] | None = None) -> None:
    if not isinstance(task, dict):
        return
    event = {
        'trigger': str(trigger or ''),
        'reason': str(reason or '')[:500],
        'tokensBefore': max(0, int(tokens_before or 0)),
        'tokensAfter': max(0, int(tokens_after or 0)),
        'tokenCountKind': 'estimated',
        'evidenceRetained': list(evidence_retained or []),
        'evidenceLost': list(evidence_lost or []),
    }
    if archive_id is not None:
        event['archiveId'] = archive_id
    task.setdefault('_contextCompactionEvents', []).append(event)


def record_mcp_search(task: dict, *, misses: int = 0) -> None:
    with _MCP_SEARCH_COUNTS_LOCK:
        task['_mcpSearchCount'] = int(task.get('_mcpSearchCount') or 0) + 1
        task['_mcpSearchMissCount'] = (
            int(task.get('_mcpSearchMissCount') or 0) + max(0, int(misses or 0)))


__all__ = [
    'PROMPT_PROFILE_EVIDENCE_VERSION', 'TOOL_SCHEMA_EVIDENCE_KEY',
    'build_prompt_profile_evidence', 'build_tool_schema_evidence',
    'capture_round_context', 'prompt_profile_evidence_matches',
    'prefix_fingerprint',
    'raw_tool_result_tokens', 'record_compaction_event', 'record_mcp_search',
    'record_tool_schema_fingerprint', 'reusable_tool_schema_metrics',
    'reusable_tool_schema_token_count',
    'stable_prefix_tokens', 'stamp_tool_exposure', 'tool_result_tokens',
    'tool_schema_fingerprint_from_evidence', 'tool_schema_tokens',
    'validated_tool_schema_token_count',
]
