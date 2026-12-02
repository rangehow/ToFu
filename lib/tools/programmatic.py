"""Production contracts for Programmatic Tool Calling (PTC) (pure-Rust backed)."""

from __future__ import annotations

import os
import threading
from typing import Any

from lib.tools import _rust_bridge as _bridge

PROGRAMMATIC_MAX_CALLS = 16
PROGRAMMATIC_MAX_CONCURRENT_CALLS = 8
PROGRAMMATIC_MAX_OUTPUT_BYTES = 1_048_576
PROGRAMMATIC_MAX_CONTINUATIONS = 4

_PROGRAMMATIC_TIERS = frozenset({'program', 'batch'})
ACTIVE_PROGRAMMATIC_MODES = frozenset({'auto', 'on'})


def programmatic_output_schema() -> dict[str, Any]:
    """Return a fresh exact schema for Tofu's canonical text envelope."""
    return dict(_bridge.call('programmatic_output_schema', {}))


def resolve_programmatic_backend(
        requested: str, *, protocol: str = '', model: str = '',
        responses_profile: str = '', base_url: str = '', oauth: str = '',
        eligible_present: bool = True, local_present: bool | None = None,
        inference_profile=None) -> str:
    """Resolve ``programmaticCalling=on`` into a concrete backend."""
    if str(requested or '').strip().lower() not in ACTIVE_PROGRAMMATIC_MODES:
        return 'off'
    if local_present is None:
        local_present = eligible_present
    if not eligible_present and not local_present:
        return 'off'
    if str(os.environ.get('TOFU_PTC_TIER') or '').strip().lower() == 'batch':
        return 'local' if local_present else 'off'
    if not eligible_present:
        return 'local'

    if inference_profile is not None:
        from lib.llm.route_features import route_feature
        return ('native_openai' if route_feature(
            inference_profile, 'responses_programmatic',
            protocol=protocol, oauth=oauth) else 'local')
    profile = str(responses_profile or '').strip().lower()
    if not profile:
        from lib.llm.responses_features import normalize_responses_feature_profile
        profile = normalize_responses_feature_profile(
            '', protocol=protocol, base_url=base_url, oauth=oauth)
    if str(protocol or '').strip().lower() == 'responses' and profile == 'openai':
        from lib.model_info._openai_gpt56 import is_official_gpt56_model
        if is_official_gpt56_model(model):
            return 'native_openai'
    return 'local'


def local_programmatic_tool_names(tools: Any) -> set[str]:
    """Project executable function identities, never hosted eligibility."""
    return set(_bridge.call('local_programmatic_tool_names', {'tools': list(tools or ())}, sanitize=True))


def programmatic_tier(model: str = '', *, provider_id: str = '',
                      requested: str = 'on') -> str:
    """Select the local interface from explicit policy, never model-name guesses."""
    del model, provider_id
    override = str(os.environ.get('TOFU_PTC_TIER') or '').strip().lower()
    return str(
        _bridge.call(
            'programmatic_tier',
            {'requested': str(requested or ''), 'env_override': override},
        )
    )


def local_ptc_guidance(tier: str, eligible: list[str] | tuple | set) -> str:
    """Return byte-stable routing text for the local backend."""
    del eligible
    return str(_bridge.call('local_ptc_guidance', {'tier': str(tier or '')}))


def eligible_programmatic_tool_names() -> set[str]:
    """Return built-ins reviewed for hosted PTC and activation decisions."""
    from lib.tools.registry import all_specs
    names: set[str] = set()
    for spec in all_specs():
        if spec.source == 'builtin':
            names.update(spec.programmatic_tools.intersection(spec.provides))
    return names


def truncate_utf8(value: str, max_bytes: int) -> tuple[str, bool]:
    """Clamp *value* without splitting a UTF-8 code point."""
    res = _bridge.call('truncate_utf8', {'value': value, 'max_bytes': int(max_bytes)})
    return str(res['text']), bool(res['truncated'])


def _text_lane_content(content: Any) -> Any:
    return _bridge.call('text_lane_content', {'content': content}, sanitize=True)


def encode_programmatic_output(content: Any, *, max_bytes: int | None = None
                               ) -> tuple[str, int, bool]:
    """Encode one tool result as the exact PTC JSON envelope."""
    res = _bridge.call(
        'encode_programmatic_output',
        {'content': content, 'max_bytes': int(max_bytes) if max_bytes is not None else None},
        sanitize=True,
    )
    return str(res['text']), int(res['consumed']), bool(res['truncated'])


class ProgrammaticResultBudget:
    """One-program, memory-bounded lane for local JavaScript child results."""

    def __init__(self, max_bytes: int = PROGRAMMATIC_MAX_OUTPUT_BYTES):
        self._max_bytes = max(0, int(max_bytes))
        self._remaining = self._max_bytes
        self._raw_bytes = 0
        self._output_bytes = 0
        self._truncated_results = 0
        self._canonical_remaining = 1024 * 1024
        self._lock = threading.Lock()

    def begin_batch(self, call_ids: list[str]) -> "ProgrammaticResultBatch":
        ordered = list(dict.fromkeys(str(call_id or '') for call_id in call_ids))
        if not ordered:
            return ProgrammaticResultBatch(self, {})
        with self._lock:
            remaining = self._remaining
        limits = {
            k: int(v)
            for k, v in _bridge.call(
                'split_batch_limits',
                {'remaining': remaining, 'call_ids': ordered},
            ).items()
        }
        return ProgrammaticResultBatch(self, limits)

    def _commit(self, *, raw_bytes: int, output_bytes: int,
                truncated_results: int) -> None:
        with self._lock:
            consumed = min(self._remaining, max(0, int(output_bytes)))
            self._remaining -= consumed
            self._raw_bytes += max(0, int(raw_bytes))
            self._output_bytes += consumed
            self._truncated_results += max(0, int(truncated_results))

    def stats(self) -> dict[str, Any]:
        with self._lock:
            return {
                'maxBytes': self._max_bytes,
                'rawBytes': self._raw_bytes,
                'outputBytes': self._output_bytes,
                'remainingBytes': self._remaining,
                'truncatedResults': self._truncated_results,
            }


class ProgrammaticResultBatch:
    """Thread-safe transient sink for one ordered child-call batch."""

    def __init__(self, owner: ProgrammaticResultBudget, limits: dict[str, int]):
        self._owner = owner
        self._limits = dict(limits)
        self._results: dict[str, dict[str, Any]] = {}
        self._finished = False
        self._lock = threading.Lock()

    def capture(self, call_id: str, content: Any) -> None:
        call_id = str(call_id or '')
        with self._lock:
            if self._finished or call_id in self._results or call_id not in self._limits:
                return
        from lib.tools.result_value import capture_result
        canonical = capture_result(content)
        text = canonical.text()
        raw_bytes = len(text.encode('utf-8'))
        visible, truncated = truncate_utf8(text, self._limits[call_id])
        delivery = {
            'content': visible,
            'rawBytes': raw_bytes,
            'outputBytes': len(visible.encode('utf-8')),
            'truncated': bool(truncated or canonical.requires_reference()
                              or canonical.retention_coverage != 'complete'),
        }
        with self._lock:
            if self._finished or call_id in self._results:
                return
            self._results[call_id] = delivery

    def result(self, call_id: str) -> dict[str, Any] | None:
        with self._lock:
            value = self._results.get(str(call_id or ''))
            return dict(value) if isinstance(value, dict) else None

    def finish(self) -> None:
        with self._lock:
            if self._finished:
                return
            self._finished = True
            values = list(self._results.values())
        self._owner._commit(
            raw_bytes=sum(int(value.get('rawBytes') or 0) for value in values),
            output_bytes=sum(int(value.get('outputBytes') or 0) for value in values),
            truncated_results=sum(bool(value.get('truncated')) for value in values),
        )


__all__ = [
    'ACTIVE_PROGRAMMATIC_MODES',
    'PROGRAMMATIC_MAX_CALLS',
    'PROGRAMMATIC_MAX_CONCURRENT_CALLS',
    'PROGRAMMATIC_MAX_OUTPUT_BYTES',
    'PROGRAMMATIC_MAX_CONTINUATIONS',
    'ProgrammaticResultBatch',
    'ProgrammaticResultBudget',
    'eligible_programmatic_tool_names',
    'encode_programmatic_output',
    'local_ptc_guidance',
    'local_programmatic_tool_names',
    'programmatic_output_schema',
    'programmatic_tier',
    'resolve_programmatic_backend',
    'truncate_utf8',
]
