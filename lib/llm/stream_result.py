"""Typed semantic result for one provider streaming attempt (Rust-backed)."""

from __future__ import annotations

from dataclasses import asdict, dataclass, replace
from enum import Enum
from typing import Any, Iterator

from lib.llm._rust_bridge import call as _rust_call


class ProviderStreamState(str, Enum):
    """Closed outcome vocabulary for a provider stream."""

    PROVIDER_FINISHED = 'provider_finished'
    CLIENT_ABORTED = 'client_aborted'
    PREMATURE_CLOSE = 'premature_close'
    MALFORMED_STREAM = 'malformed_stream'
    SEMANTIC_PROGRESS_TIMEOUT = 'semantic_progress_timeout'
    NO_ACTIONABLE_OUTPUT = 'no_actionable_output'
    EMPTY_RESPONSE = 'empty_response'
    TOOL_PAYLOAD_MISSING = 'tool_payload_missing'
    GATEWAY_LIMIT_RESPONSE = 'gateway_limit_response'
    UNKNOWN = 'unknown'


# Contract literals (verified by tofu-xtask and mirrored in Rust).
_GATEWAY_LIMIT_MAX_CHARS = 120
_GATEWAY_LIMIT_PHRASES = (
    '当前小时请求过于频繁',
    '请求过于频繁',
    'rate limit exceeded',
    'too many requests',
    '请求频率过高',
    '已达到 rate limit',
    'quota exceeded',
    '超出频率限制',
)


def is_gateway_limit_response(content, finish_reason, tool_call_count) -> bool:
    """True when a ``stop`` body is a gateway throttle notice, not an answer."""
    return bool(_rust_call("stream_is_gateway_limit_response", {
        "content": content if isinstance(content, str) else None,
        "finish_reason": finish_reason if isinstance(finish_reason, str) else None,
        "tool_call_count": int(tool_call_count or 0),
    }))


_MAX_EVIDENCE_DIAGNOSTICS = 4
_MAX_EVIDENCE_DIAGNOSTIC_CHARS = 240


@dataclass(frozen=True, slots=True)
class ProviderStreamEvidence:
    """Fixed-shape, bounded observations from one provider attempt."""

    request_elapsed_ms: int = 0
    response_headers_seen: bool = False
    transport_byte_count: int = 0
    sse_event_count: int = 0
    reasoning_chars: int = 0
    reasoning_chunks: int = 0
    content_chars: int = 0
    content_chunks: int = 0
    tool_call_count: int = 0
    tool_argument_chars: int = 0
    tool_argument_chunks: int = 0
    provider_finish_seen: bool = False
    done_seen: bool = False
    malformed_frame_count: int = 0
    semantic_progress_timeout: bool = False
    semantic_idle_timeout_ms: int = 0
    empty_response: bool = False
    tool_payload_missing: bool = False
    tool_payload_missing_cause: str = ''
    client_aborted: bool = False
    last_semantic_progress_age_ms: int = 0
    last_transport_activity_age_ms: int = 0
    diagnostics: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        numeric_fields = (
            'request_elapsed_ms', 'transport_byte_count', 'sse_event_count',
            'reasoning_chars', 'reasoning_chunks', 'content_chars',
            'content_chunks', 'tool_call_count', 'tool_argument_chars',
            'tool_argument_chunks', 'malformed_frame_count',
            'semantic_idle_timeout_ms',
            'last_semantic_progress_age_ms',
            'last_transport_activity_age_ms',
        )
        for field_name in numeric_fields:
            if getattr(self, field_name) < 0:
                raise ValueError(f'{field_name} must be non-negative')
        if len(self.diagnostics) > _MAX_EVIDENCE_DIAGNOSTICS:
            raise ValueError('stream evidence diagnostics exceed bound')
        if any(
                not isinstance(value, str)
                or len(value) > _MAX_EVIDENCE_DIAGNOSTIC_CHARS
                for value in self.diagnostics):
            raise ValueError('stream evidence diagnostic is invalid or too long')
        if self.tool_payload_missing_cause not in {
                '', 'gateway_no_payload', 'filtered'}:
            raise ValueError('invalid tool payload missing cause')

    @property
    def has_content(self) -> bool:
        return self.content_chars > 0


def _legacy_evidence(
    *,
    state: ProviderStreamState,
    usage: Any,
    saw_done: bool,
    saw_finish_reason: bool,
    malformed_frame_count: int,
) -> ProviderStreamEvidence:
    """Build bounded evidence once at the historical tuple boundary."""
    ev = _rust_call("stream_legacy_evidence", {
        "state": state.value,
        "usage": usage if isinstance(usage, dict) else None,
        "saw_done": bool(saw_done),
        "saw_finish_reason": bool(saw_finish_reason),
        "malformed_frame_count": int(malformed_frame_count),
    })
    return ProviderStreamEvidence(
        request_elapsed_ms=int(ev["request_elapsed_ms"]),
        response_headers_seen=bool(ev["response_headers_seen"]),
        transport_byte_count=int(ev["transport_byte_count"]),
        sse_event_count=int(ev["sse_event_count"]),
        reasoning_chars=int(ev["reasoning_chars"]),
        reasoning_chunks=int(ev["reasoning_chunks"]),
        content_chars=int(ev["content_chars"]),
        content_chunks=int(ev["content_chunks"]),
        tool_call_count=int(ev["tool_call_count"]),
        tool_argument_chars=int(ev["tool_argument_chars"]),
        tool_argument_chunks=int(ev["tool_argument_chunks"]),
        provider_finish_seen=bool(ev["provider_finish_seen"]),
        done_seen=bool(ev["done_seen"]),
        malformed_frame_count=int(ev["malformed_frame_count"]),
        semantic_progress_timeout=bool(ev["semantic_progress_timeout"]),
        semantic_idle_timeout_ms=int(ev["semantic_idle_timeout_ms"]),
        empty_response=bool(ev["empty_response"]),
        tool_payload_missing=bool(ev["tool_payload_missing"]),
        tool_payload_missing_cause=str(ev["tool_payload_missing_cause"]),
        client_aborted=bool(ev["client_aborted"]),
        last_semantic_progress_age_ms=int(ev["last_semantic_progress_age_ms"]),
        last_transport_activity_age_ms=int(ev["last_transport_activity_age_ms"]),
    )


def project_legacy_stream_usage(
    usage: dict[str, Any] | None,
    *,
    state: ProviderStreamState,
    evidence: ProviderStreamEvidence,
) -> dict[str, Any]:
    """Compatibility projection derived only from typed evidence."""
    return _rust_call("stream_project_legacy_usage", {
        "usage": usage if isinstance(usage, dict) else None,
        "state": state.value,
        "evidence": asdict(evidence),
    })


class UnverifiedProviderStreamError(RuntimeError):
    """Raised when a consumer tries to adopt an unverified provider result."""

    def __init__(self, result: 'ProviderStreamResult', *, context: str = ''):
        self.result = result
        self.context = context
        prefix = f'{context}: ' if context else ''
        super().__init__(
            f'{prefix}provider stream is not verified complete '
            f'(state={result.state.value})')


def classify_provider_stream_state(
    *,
    aborted: bool,
    saw_finish_reason: bool,
    malformed_frame_count: int,
    empty_response: bool,
    tool_payload_missing: bool,
    semantic_progress_timeout: bool = False,
    no_actionable_timeout: bool = False,
    gateway_limit_response: bool = False,
) -> ProviderStreamState:
    """Derive exactly one state from parser evidence, in failure priority."""
    if aborted:
        return ProviderStreamState.CLIENT_ABORTED
    if malformed_frame_count > 0:
        return ProviderStreamState.MALFORMED_STREAM
    if semantic_progress_timeout or no_actionable_timeout:
        return ProviderStreamState.SEMANTIC_PROGRESS_TIMEOUT
    if not saw_finish_reason:
        return ProviderStreamState.PREMATURE_CLOSE
    if tool_payload_missing:
        return ProviderStreamState.TOOL_PAYLOAD_MISSING
    if empty_response:
        return ProviderStreamState.EMPTY_RESPONSE
    if gateway_limit_response:
        return ProviderStreamState.GATEWAY_LIMIT_RESPONSE
    return ProviderStreamState.PROVIDER_FINISHED


def _state_from_legacy_usage(
    finish_reason: str | None,
    usage: Any,
) -> ProviderStreamState:
    if isinstance(usage, dict):
        raw = usage.get('_stream_state') or usage.get('streamState')
        if isinstance(raw, ProviderStreamState):
            return raw
    state_str = _rust_call("stream_state_from_legacy_usage", {
        "finish_reason": finish_reason if isinstance(finish_reason, str) else None,
        "usage": usage if isinstance(usage, dict) else None,
    })
    try:
        return ProviderStreamState(state_str)
    except ValueError:
        return ProviderStreamState.UNKNOWN


@dataclass(frozen=True, slots=True)
class ProviderStreamResult:
    """One parsed provider attempt with explicit completion evidence."""

    message: dict[str, Any]
    compatibility_finish_reason: str
    usage: dict[str, Any] | None
    state: ProviderStreamState
    provider_finish_reason: str | None = None
    saw_done: bool = False
    saw_finish_reason: bool = False
    malformed_frame_count: int = 0
    evidence: ProviderStreamEvidence | None = None

    def __post_init__(self) -> None:
        if not isinstance(self.state, ProviderStreamState):
            raise TypeError('state must be a ProviderStreamState')
        if self.malformed_frame_count < 0:
            raise ValueError('malformed_frame_count must be non-negative')
        evidence = self.evidence
        if evidence is None:
            evidence = _legacy_evidence(
                state=self.state,
                usage=self.usage,
                saw_done=self.saw_done,
                saw_finish_reason=self.saw_finish_reason,
                malformed_frame_count=self.malformed_frame_count,
            )
            object.__setattr__(self, 'evidence', evidence)
        elif not isinstance(evidence, ProviderStreamEvidence):
            raise TypeError('evidence must be ProviderStreamEvidence')
        if evidence.done_seen != self.saw_done:
            raise ValueError('evidence.done_seen and saw_done must agree')
        if evidence.provider_finish_seen != self.saw_finish_reason:
            raise ValueError('evidence.provider_finish_seen and saw_finish_reason must agree')
        if evidence.malformed_frame_count != self.malformed_frame_count:
            raise ValueError('evidence malformed count and malformed_frame_count must agree')
        has_provider_finish = bool(self.provider_finish_reason)
        if self.saw_finish_reason != has_provider_finish:
            raise ValueError('saw_finish_reason and provider_finish_reason must agree')
        if (self.state is ProviderStreamState.PROVIDER_FINISHED
                and not self.saw_finish_reason):
            raise ValueError('provider_finished requires an observed provider finish frame')
        if (self.state is ProviderStreamState.MALFORMED_STREAM
                and self.malformed_frame_count < 1):
            raise ValueError('malformed_stream requires at least one malformed frame')
        if (self.state is ProviderStreamState.PREMATURE_CLOSE
                and self.saw_finish_reason):
            raise ValueError('premature_close cannot carry an observed provider finish frame')
        if (self.state in {
                ProviderStreamState.EMPTY_RESPONSE,
                ProviderStreamState.TOOL_PAYLOAD_MISSING,
        } and not self.saw_finish_reason):
            raise ValueError(f'{self.state.value} requires an observed provider finish frame')
        if (self.state in {
                ProviderStreamState.SEMANTIC_PROGRESS_TIMEOUT,
                ProviderStreamState.NO_ACTIONABLE_OUTPUT,
        } and not evidence.semantic_progress_timeout):
            raise ValueError(f'{self.state.value} requires matching typed evidence')

    @property
    def finish_reason(self) -> str:
        return self.compatibility_finish_reason

    @property
    def is_verified_complete(self) -> bool:
        return self.state is ProviderStreamState.PROVIDER_FINISHED

    def require_verified(self, *, context: str = '') -> 'ProviderStreamResult':
        if not self.is_verified_complete:
            raise UnverifiedProviderStreamError(self, context=context)
        return self

    def with_usage(self, usage: dict[str, Any] | None) -> 'ProviderStreamResult':
        normalized_usage = project_legacy_stream_usage(
            usage, state=self.state, evidence=self.evidence,
        )
        ev = self.evidence
        normalized_usage['_stream_terminal'] = {
            'state': self.state.value,
            'provider_finish_reason': self.provider_finish_reason,
            'finish_seen': ev.provider_finish_seen,
            'done_seen': ev.done_seen,
            'malformed_frames': ev.malformed_frame_count,
            'transport_bytes': ev.transport_byte_count,
            'sse_events': ev.sse_event_count,
            'content_chars': ev.content_chars,
            'reasoning_chars': ev.reasoning_chars,
            'tool_calls': ev.tool_call_count,
            'tool_argument_chars': ev.tool_argument_chars,
        }
        return replace(self, usage=normalized_usage)

    def as_legacy_tuple(self) -> tuple[dict[str, Any], str, dict[str, Any] | None]:
        return self.message, self.compatibility_finish_reason, self.usage

    def __iter__(self) -> Iterator[Any]:
        return iter(self.as_legacy_tuple())

    def __len__(self) -> int:
        return 3

    def __getitem__(self, index: int | slice) -> Any:
        return self.as_legacy_tuple()[index]

    @classmethod
    def from_legacy(
        cls,
        message: dict[str, Any] | None,
        finish_reason: str | None,
        usage: dict[str, Any] | None,
    ) -> 'ProviderStreamResult':
        state = _state_from_legacy_usage(finish_reason, usage)
        values = dict(usage) if isinstance(usage, dict) else None
        saw_finish = bool(
            finish_reason
            and finish_reason not in {
                'premature_close', 'abnormal_stop', 'aborted', 'interrupted',
                'error', 'timeout',
            }
            and state not in {
                ProviderStreamState.PREMATURE_CLOSE,
                ProviderStreamState.CLIENT_ABORTED,
                ProviderStreamState.SEMANTIC_PROGRESS_TIMEOUT,
                ProviderStreamState.NO_ACTIONABLE_OUTPUT,
                ProviderStreamState.UNKNOWN,
            }
            and not (values or {}).get('_missing_finish_reason')
        )
        raw_malformed_count = (values or {}).get('_malformed_frames') or 0
        try:
            malformed_frame_count = max(0, int(raw_malformed_count))
        except (TypeError, ValueError, OverflowError):
            malformed_frame_count = 1 if raw_malformed_count else 0
        if state is ProviderStreamState.MALFORMED_STREAM:
            malformed_frame_count = max(1, malformed_frame_count)
        if values is not None:
            values['_stream_state'] = state.value
        evidence = _legacy_evidence(
            state=state,
            usage=values,
            saw_done=bool(values and not values.get('_missing_done')),
            saw_finish_reason=saw_finish,
            malformed_frame_count=malformed_frame_count,
        )
        return cls(
            message=message or {'role': 'assistant', 'content': ''},
            compatibility_finish_reason=str(finish_reason or 'stop'),
            usage=values,
            state=state,
            provider_finish_reason=(str(finish_reason) if saw_finish else None),
            saw_done=bool(values and not values.get('_missing_done')),
            saw_finish_reason=saw_finish,
            malformed_frame_count=malformed_frame_count,
            evidence=evidence,
        )


def ensure_provider_stream_result(value: Any) -> ProviderStreamResult:
    if isinstance(value, ProviderStreamResult):
        return value
    if isinstance(value, (tuple, list)) and len(value) == 3:
        return ProviderStreamResult.from_legacy(value[0], value[1], value[2])
    raise TypeError(
        'provider stream call must return ProviderStreamResult or a 3-item '
        'legacy tuple')


def require_verified_provider_stream_result(
    value: Any,
    *,
    context: str = '',
) -> ProviderStreamResult:
    return ensure_provider_stream_result(value).require_verified(
        context=context)


__all__ = [
    'ProviderStreamEvidence',
    'ProviderStreamResult',
    'ProviderStreamState',
    'UnverifiedProviderStreamError',
    'classify_provider_stream_state',
    'ensure_provider_stream_result',
    'project_legacy_stream_usage',
    'require_verified_provider_stream_result',
]
