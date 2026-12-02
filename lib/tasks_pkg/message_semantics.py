"""Model-context message identity and counting; no storage or transport I/O.

Single-path Rust implementation backed by `tofu-tasks-core::policy_and_modes`.
"""
from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.turn_initiation import INITIATOR_HUMAN, resolve_initiator

SOURCE_FIELDS = (
    '_turnId', '_sourceActor', '_initiator', '_isMeta', '_contextComposer',
    '_isVuDirective', '_isVirtualUser', '_isInboxInject', '_containsHumanSteer',
)
_CLASSIFY_FIELDS = ('role', 'origin', *SOURCE_FIELDS)


def _source_subset(message: Any) -> dict[str, Any] | None:
    if not isinstance(message, Mapping):
        return None
    return {k: message[k] for k in _CLASSIFY_FIELDS if k in message}


def is_request_message(message: Any) -> bool:
    """The request a model context answers, excluding historical/context carriers."""
    sub = _source_subset(message)
    if sub is None:
        return False
    return bool(_bridge.call('policy_and_modes.is_request_message', {'message': sub}, sanitize=True))


def is_human_message(message: Any) -> bool:
    """Human requests/operator steering, excluding program-initiated input and carriers."""
    sub = _source_subset(message)
    if sub is None:
        return False
    return bool(_bridge.call('policy_and_modes.is_human_message', {'message': sub}, sanitize=True))


def preserve_source(source: Mapping, target: dict) -> dict:
    """Copy only declared source identity, never arbitrary private fields."""
    sub_src = _source_subset(source) or {}
    sub_tgt = {k: target[k] for k in SOURCE_FIELDS if k in target}
    merged = _bridge.call(
        'policy_and_modes.preserve_source',
        {'source': sub_src, 'target': sub_tgt},
        sanitize=True,
    )
    for k, v in merged.items():
        if k in source:
            target[k] = source[k]
        else:
            target[k] = v
    return target


def same_source_boundary(left: Mapping, right: Mapping) -> bool:
    """Legacy messages may merge; explicit Turn/source boundaries must survive."""
    return bool(_bridge.call(
        'policy_and_modes.same_source_boundary',
        {
            'left': {k: left[k] for k in SOURCE_FIELDS if k in left},
            'right': {k: right[k] for k in SOURCE_FIELDS if k in right},
        },
        sanitize=True,
    ))


@dataclass(frozen=True, slots=True)
class MessageCounts:
    """Explicit units; wire item and durable Turn counts belong to their owners."""
    model_messages: int
    human_messages: int
    tool_results: int
    tool_batches: int


def count_messages(messages) -> MessageCounts:
    projected = [
        {
            **({k: m[k] for k in _CLASSIFY_FIELDS if k in m}),
            'tool_calls': bool(m.get('tool_calls')),
        } if isinstance(m, Mapping) else None
        for m in messages
    ]
    res = _bridge.call('policy_and_modes.count_messages', {'messages': projected}, sanitize=True)
    return MessageCounts(
        int(res['model_messages']),
        int(res['human_messages']),
        int(res['tool_results']),
        int(res['tool_batches']),
    )


def has_model_media(message: Mapping) -> bool:
    """Conservative external-source gate for revision-only history validation."""
    subset = {
        k: message[k]
        for k in ('_modelImageSources', 'attachments', 'content', '_responses_items', '_anthropic_content_blocks')
        if k in message
    }
    return bool(_bridge.call('policy_and_modes.has_model_media', {'message': subset}, sanitize=True))


def has_nested_model_media(value) -> bool:
    """Detect structured media even inside retained tool results or segments."""
    if not isinstance(value, (dict, list)):
        return False
    return bool(_bridge.call('policy_and_modes.has_nested_model_media', {'value': value}, sanitize=True))
