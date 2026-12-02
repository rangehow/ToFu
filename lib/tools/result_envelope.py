"""Bounded tool-result evidence and sparse model-delivery contracts (pure-Rust backed)."""

from __future__ import annotations

import json
from dataclasses import asdict, dataclass, field, replace
from typing import Any, Literal, Mapping

from lib.tools import _rust_bridge as _bridge

ToolResultStatus = Literal["ok", "partial", "error"]
ToolResultRecoveryKind = Literal["source"]

TOOL_RESULT_CONTRACT_VERSION = "tofu.tool-result/v2"
TOOL_RESULT_EVIDENCE_CONTRACT_VERSION = "tofu.tool-result-evidence/v1"


@dataclass(frozen=True)
class ToolResultProgramInputV2:
    """A bounded task-turn snapshot selector, never a freshness assertion."""
    ref: str
    received_bytes: int
    source_coverage: str = 'unknown'
    json_type: str | None = None

    def __post_init__(self):
        from lib.tools.program_contract import MAX_OUTPUT_BYTES, ProgramExecutionError
        from lib.tools.program_results import validate_program_reference_selector
        try:
            validate_program_reference_selector({'ref': self.ref}, {})
        except ProgramExecutionError as exc:
            raise ValueError('Invalid program input reference') from exc
        if (type(self.received_bytes) is not int or not 0 <= self.received_bytes <= MAX_OUTPUT_BYTES
                or self.source_coverage not in {'unknown', 'complete'}
                or (self.json_type is not None and (not isinstance(self.json_type, str) or self.json_type not in
                    {'array', 'object', 'string', 'number', 'boolean', 'null'}))):
            raise ValueError('Invalid program input metadata')

    @property
    def read_expression(self):
        selector = json.dumps({'ref': self.ref}, separators=(',', ':'))
        return 'tools.result(' + selector + ')'

    def to_dict(self):
        value = {
            'ref': self.ref, 'read': self.read_expression, 'bytes': self.received_bytes,
            'sourceCoverage': self.source_coverage, 'retentionCoverage': 'complete',
            'scope': 'task_turn',
        }
        if self.json_type is not None:
            value['jsonType'] = self.json_type
        return value

    @classmethod
    def from_dict(cls, value):
        if not isinstance(value, Mapping):
            return None
        res = _bridge.call('validate_program_input_dict', {'value': dict(value)}, sanitize=True)
        if not isinstance(res, dict):
            return None
        try:
            return cls(res['ref'], res['bytes'], res['sourceCoverage'], res.get('jsonType'))
        except (TypeError, ValueError):
            return None


def _compact_json(value: Any) -> str:
    return json.dumps(
        value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), default=str)


def _model_projection(value: Mapping[str, Any]) -> tuple[str, str]:
    res = _bridge.call('model_projection', {'value': dict(value)}, sanitize=True)
    return str(res['model_text']), str(res['projection_kind'])


def _evidence_projection(
    value: Mapping[str, Any], *, model_text: str, envelope_text: str,
    projection_kind: str,
) -> dict[str, Any]:
    return dict(
        _bridge.call(
            'evidence_projection',
            {
                'value': dict(value),
                'model_text': model_text,
                'envelope_text': envelope_text,
                'projection_kind': projection_kind,
            },
            sanitize=True,
        )
    )


def with_program_input(content, metadata):
    """Add host-issued metadata only to native V2 delivery, never source JSON."""
    from lib.tools.result_value import TrustedResultText
    if not isinstance(content, TrustedResultText) or not content.envelope:
        return content
    prog = metadata.to_dict() if isinstance(metadata, ToolResultProgramInputV2) else None
    updated = _bridge.call(
        'with_program_input_text',
        {'envelope_text': str(content), 'program_input': prog},
        sanitize=True,
    )
    if updated is None:
        return content
    return TrustedResultText(str(updated), canonical=content.canonical, envelope=True)


@dataclass(frozen=True)
class ToolResultDelivery:
    """One model-visible result plus its non-semantic internal evidence."""

    model_text: str
    evidence: Mapping[str, Any] | None = None


def split_tool_result_delivery(content: Any) -> ToolResultDelivery:
    """Split an internal V2 envelope from the sparse text sent to the model."""
    from lib.tools.result_value import TrustedResultText
    if isinstance(content, ToolResultEnvelopeV2):
        content = content.to_envelope_text()
    envelope_text = content if isinstance(content, str) else _compact_json(content)
    if not isinstance(content, TrustedResultText) or not content.envelope:
        return ToolResultDelivery(model_text=envelope_text)
    res = _bridge.call('split_trusted_envelope', {'envelope_text': envelope_text})
    return ToolResultDelivery(model_text=str(res['model_text']), evidence=res.get('evidence'))


def model_text_from_tool_result(content: Any) -> str:
    """Return exactly the text that belongs in a model tool-result message."""
    return split_tool_result_delivery(content).model_text


def sparse_result_items(value: Any) -> list[Any] | None:
    """Return the items of a V2 envelope or its sparse model projection."""
    if not isinstance(value, dict):
        return None
    res = _bridge.call('sparse_result_items', {'value': value}, sanitize=True)
    return list(res) if isinstance(res, list) else None


@dataclass(frozen=True)
class ToolResultErrorV2:
    code: str
    retryable: bool
    next_action: str
    message: str = ""


@dataclass(frozen=True)
class ToolResultRecoveryV2:
    """Request a new observation; never promises historical byte recovery."""

    kind: ToolResultRecoveryKind
    tool: str
    arguments: Mapping[str, Any] = field(default_factory=dict)
    observation: str = 'new'
    historicalRecovery: bool = False

    def __post_init__(self) -> None:
        if self.kind != "source":
            raise ValueError("ToolResultRecoveryV2.kind must be source")
        if not str(self.tool or "").strip():
            raise ValueError("ToolResultRecoveryV2.tool is required")
        if not isinstance(self.arguments, Mapping):
            raise ValueError("ToolResultRecoveryV2.arguments must be an object")


@dataclass(frozen=True)
class ToolResultEnvelopeV2:
    """Bounded internal result record with source-aware recovery evidence."""

    status: ToolResultStatus
    summary: str
    items: tuple[Any, ...] = ()
    artifact_ref: str = ""
    cursor: str = ""
    truncated: bool = False
    raw_bytes: int = 0
    visible_bytes: int = 0
    observed_at_ms: int = 0
    world_version: str = ""
    evidence_id: str = ""
    error: ToolResultErrorV2 | None = None
    recovery: ToolResultRecoveryV2 | None = None
    program_input: ToolResultProgramInputV2 | None = None
    contract_version: str = field(default=TOOL_RESULT_CONTRACT_VERSION, init=False)

    def __post_init__(self) -> None:
        if self.program_input is not None and not isinstance(self.program_input, ToolResultProgramInputV2):
            raise ValueError('program_input must be validated metadata')
        if len(self.items) > 64:
            raise ValueError("ToolResultEnvelopeV2.items may contain at most 64 items")
        if self.status == "error" and self.error is None:
            raise ValueError("error status requires a typed error")
        if self.status != "error" and self.error is not None:
            raise ValueError("typed error requires error status")
        if self.status == "ok" and self.truncated:
            raise ValueError("truncated results must use partial status")
        if self.raw_bytes < 0 or self.visible_bytes < 0:
            raise ValueError("byte counts must be non-negative")

    def to_dict(self) -> dict[str, Any]:
        value = {
            "contractVersion": self.contract_version,
            "status": self.status,
            "summary": self.summary,
            "items": list(self.items),
            "artifactRef": self.artifact_ref,
            "cursor": self.cursor,
            "truncated": self.truncated,
            "rawBytes": self.raw_bytes,
            "visibleBytes": self.visible_bytes,
            "freshness": {
                "observedAtMs": self.observed_at_ms,
                "worldVersion": self.world_version,
            },
            "evidenceId": self.evidence_id,
            "error": asdict(self.error) if self.error else None,
        }
        if self.recovery is not None:
            value["recovery"] = asdict(self.recovery)
        if self.program_input is not None:
            value['programInput'] = self.program_input.to_dict()
        return value

    def to_envelope_text(self) -> str:
        """Serialize the complete internal evidence envelope."""
        from lib.tools.result_value import TrustedResultText, capture_result
        text = _compact_json(self.to_dict())
        canonical = capture_result(text, execution_status='error') if self.error else None
        return TrustedResultText(text, canonical=canonical, envelope=True)

    def to_model_text(self) -> str:
        """Serialize only the sparse semantic projection visible to the model."""
        text = _model_projection(self.to_dict())[0]
        if self.error is not None:
            from lib.tools.result_value import TrustedResultText, capture_result
            return TrustedResultText(
                text, canonical=capture_result(text, execution_status='error'))
        return text

    def with_visible_bytes(self) -> "ToolResultEnvelopeV2":
        """Return a copy whose model-visible UTF-8 size is exact."""
        size = len(_model_projection(self.to_dict())[0].encode("utf-8", errors="replace"))
        return self if self.visible_bytes == size else replace(self, visible_bytes=size)

    @classmethod
    def from_legacy(cls, content: Any, *, status: ToolResultStatus = "ok",
                    observed_at_ms: int = 0, world_version: str = "",
                    evidence_id: str = "") -> "ToolResultEnvelopeV2":
        if not isinstance(content, str):
            content = json.dumps(content, ensure_ascii=False, default=str)
        raw_len = len(content.encode("utf-8", errors="replace"))
        evidence = evidence_id or str(_bridge.call('legacy_evidence_id', {'content': content}))
        return cls(
            status=status,
            summary=content,
            raw_bytes=raw_len,
            visible_bytes=raw_len,
            observed_at_ms=max(0, int(observed_at_ms or 0)),
            world_version=str(world_version or ""),
            evidence_id=evidence,
        ).with_visible_bytes()


def tool_error_next_action(value: Any) -> str:
    """Bound recovery advice without inferring replay safety from retryability."""
    return str(
        _bridge.call(
            'tool_error_next_action',
            {'value': str(value) if value is not None else None},
        )
    )


def typed_tool_error(code: str, *, retryable: bool, next_action: str,
                     message: str = "") -> ToolResultEnvelopeV2:
    error = ToolResultErrorV2(
        code=str(code or "tool_error")[:96],
        retryable=bool(retryable),
        next_action=tool_error_next_action(next_action),
        message=str(message or "")[:500],
    )
    return ToolResultEnvelopeV2(
        status="error", summary=error.message or error.code,
        error=error).with_visible_bytes()


def tool_result_error(value: Any) -> ToolResultErrorV2 | None:
    """Parse a canonical envelope or sparse typed model error."""
    if isinstance(value, ToolResultEnvelopeV2):
        return value.error if value.status == "error" else None
    if not isinstance(value, (str, dict)):
        return None
    res = _bridge.call('tool_result_error', {'value': value}, sanitize=True)
    if not isinstance(res, dict):
        return None
    return ToolResultErrorV2(
        code=str(res['code']),
        retryable=bool(res['retryable']),
        next_action=str(res['next_action']),
        message=str(res['message']),
    )


def tool_result_observation(
    content: Any, evidence: Mapping[str, Any] | None = None,
) -> dict[str, Any] | None:
    """Reconstruct one server-side V2 observation without bloating model text."""
    content_text = content if isinstance(content, str) else _compact_json(content)
    res = _bridge.call(
        'tool_result_observation',
        {
            'content_text': content_text,
            'evidence': dict(evidence) if isinstance(evidence, Mapping) else None,
        },
        sanitize=True,
    )
    return dict(res) if isinstance(res, dict) else None


def nonretryable_tool_error_code(value: Any) -> str | None:
    """Return the stable code only for an explicit non-retryable V2 error."""
    error = tool_result_error(value)
    return error.code if error is not None and not error.retryable else None


def nonretryable_batch_error(errors) -> ToolResultEnvelopeV2 | None:
    """Combine already-owned child failures; absent/success/retryable breaks proof."""
    errors = tuple(errors)
    if not errors or any(not isinstance(error, ToolResultErrorV2) or error.retryable
                         for error in errors):
        return None
    failure = typed_tool_error(
        'tool_batch_failed', retryable=False,
        message='Every child in this batch failed and cannot be retried unchanged.',
        next_action=(
            'Inspect each child error and use corrected arguments or another authorized tool. '
            'Do not replay the unchanged batch or uncertain effects; independent work may continue.'))
    return replace(failure, items=({'failureCodes': [error.code for error in errors]},))


__all__ = [
    "TOOL_RESULT_CONTRACT_VERSION", "TOOL_RESULT_EVIDENCE_CONTRACT_VERSION",
    "ToolResultDelivery", "ToolResultEnvelopeV2", "ToolResultErrorV2",
    "ToolResultRecoveryV2", "model_text_from_tool_result",
    "nonretryable_tool_error_code", "nonretryable_batch_error", "sparse_result_items",
    "split_tool_result_delivery",
    "tool_error_next_action", "tool_result_error", "tool_result_observation", "typed_tool_error",
]
