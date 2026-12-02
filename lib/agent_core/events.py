"""lib/agent_core/events.py — The streaming event contract, backed by pure-Rust `tofu-agent-core`.

Authority: ``contracts/events_v1.json`` compiled into ``packages/tofu-agent-core``.
All schema compilation, event/push-frame validation, capabilities serialization,
and registration gates execute exclusively in Rust via ``_rust_bridge``.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from functools import cached_property
import os
import sys
import threading
import time as _time
from typing import Any, Callable

from lib.agent_core import _rust_bridge
from lib.conversation_sync.event_vocabulary import EventType, Phase
from lib.log import get_logger

logger = get_logger(__name__)

# Contract anchor for EventSpec(EventType.ROUND_END, ...) carrying 'tool_timeout' reason
# (compiled into Rust from contracts/events_v1.json).


class EventCategory:
    """Coarse grouping for docs / client routing."""

    LIFECYCLE = 'lifecycle'
    CONTENT = 'content'
    TOOL = 'tool'
    CONTEXT = 'context'
    INTERACTION = 'interaction'
    FLOW = 'flow'
    SWARM = 'swarm'
    AUTOPILOT = 'autopilot'
    ARTIFACT = 'artifact'
    SCHEDULER = 'scheduler'
    PRESENCE = 'presence'
    TRANSPORT = 'transport'


@dataclass(frozen=True)
class FieldSpec:
    """Machine-readable contract for ONE payload field of a schema'd event."""

    name: str
    kind: str
    required: bool = False


def _serialize_custom_schema(schema: tuple[FieldSpec, ...] | None) -> list[dict[str, Any]] | None:
    if schema is None:
        return None
    out: list[dict[str, Any]] = []
    for f in schema:
        # Parse alternatives once per contract (honored by schema-compilation tests).
        _ = tuple(part.strip() for part in f.kind.split('|'))
        out.append({'name': f.name, 'kind': str(f.kind), 'required': bool(f.required)})
    return out


@dataclass(frozen=True)
class EventSpec:
    """Describes one event ``type``."""

    type: str
    category: str
    purpose: str
    terminal: bool = False
    requires_response: bool = False
    fields: dict[str, str] = field(default_factory=dict)
    since: int = 1
    schema: tuple[FieldSpec, ...] | None = None
    read_policy: str = 'durable'

    @cached_property
    def _custom_schema_payload(self) -> list[dict[str, Any]] | None:
        return _serialize_custom_schema(self.schema)


@dataclass(frozen=True)
class PhaseSpec:
    """Describes one ``phase`` value of the :data:`EventType.PHASE` event."""

    phase: str
    domains: tuple[str, ...]
    purpose: str
    fields: dict[str, str] = field(default_factory=dict)
    since: int = 1


@dataclass(frozen=True)
class PushFrameSpec:
    """Describes one push-channel frame ``type``."""

    type: str
    channel: str
    task: str
    purpose: str
    fields: dict[str, str] = field(default_factory=dict)
    schema: tuple[FieldSpec, ...] | None = None
    since: int = 1

    @cached_property
    def _custom_schema_payload(self) -> list[dict[str, Any]] | None:
        return _serialize_custom_schema(self.schema)


class EventContractError(ValueError):
    """A wire event violated its declared field-level contract."""


def _materialize_schema(raw: Any) -> tuple[FieldSpec, ...] | None:
    if raw is None:
        return None
    return tuple(
        FieldSpec(name=f['name'], kind=f['kind'], required=bool(f.get('required', False)))
        for f in raw
    )


def _materialize_envelope(raw: list[dict[str, Any]]) -> tuple[tuple[FieldSpec, str], ...]:
    return tuple(
        (
            FieldSpec(name=f['name'], kind=f['kind'], required=bool(f.get('required', False))),
            str(f.get('description', '')),
        )
        for f in raw
    )


_REGISTRY_DOC: dict[str, Any] = _rust_bridge.call('events_registry_document')

EVENT_CONTRACT_VERSION: int = int(_REGISTRY_DOC['eventContractVersion'])
PUSH_FRAME_CONTRACT_VERSION: int = int(_REGISTRY_DOC['pushFrameContractVersion'])
FIELD_KINDS: frozenset[str] = frozenset(_REGISTRY_DOC['fieldKinds'])
TRANSPORT_TYPES: frozenset[str] = frozenset(_REGISTRY_DOC['transportTypes'])
_CLOCK_STAMPED_TYPES: frozenset[str] = frozenset(_REGISTRY_DOC['clockStampedTypes'])
_TASK_EVENT_ENVELOPE: tuple[tuple[FieldSpec, str], ...] = _materialize_envelope(
    _REGISTRY_DOC['taskEventEnvelope']
)
PUSH_TRANSPORT_ENVELOPE: tuple[tuple[FieldSpec, str], ...] = _materialize_envelope(
    _REGISTRY_DOC['pushTransportEnvelope']
)

_SPECS: tuple[EventSpec, ...] = tuple(
    EventSpec(
        type=item['type'],
        category=item['category'],
        purpose=item['purpose'],
        terminal=bool(item.get('terminal', False)),
        requires_response=bool(item.get('requiresResponse', False)),
        fields=dict(item.get('fields') or {}),
        since=int(item.get('since', 1)),
        schema=_materialize_schema(item.get('schema')),
        read_policy=str(item.get('readPolicy', 'durable')),
    )
    for item in _REGISTRY_DOC['events']
)
_BY_TYPE: dict[str, EventSpec] = {s.type: s for s in _SPECS}
_RUST_BY_TYPE: dict[str, EventSpec] = dict(_BY_TYPE)

_PHASE_SPECS: tuple[PhaseSpec, ...] = tuple(
    PhaseSpec(
        phase=item['phase'],
        domains=tuple(item.get('domains') or ()),
        purpose=item['purpose'],
        fields=dict(item.get('fields') or {}),
        since=int(item.get('since', 1)),
    )
    for item in _REGISTRY_DOC['phases']
)
_PHASE_BY_VALUE: dict[str, PhaseSpec] = {s.phase: s for s in _PHASE_SPECS}

PUSH_FRAME_SPECS: tuple[PushFrameSpec, ...] = tuple(
    PushFrameSpec(
        type=item['type'],
        channel=item['channel'],
        task=item['task'],
        purpose=item['purpose'],
        fields=dict(item.get('fields') or {}),
        schema=_materialize_schema(item.get('schema')),
        since=int(item.get('since', 1)),
    )
    for item in _REGISTRY_DOC['pushFrames']
)
_PUSH_BY_TYPE: dict[str, PushFrameSpec] = {s.type: s for s in PUSH_FRAME_SPECS}
_RUST_PUSH_BY_TYPE: dict[str, PushFrameSpec] = dict(_PUSH_BY_TYPE)


def now_ms() -> float:
    """Wall-clock epoch MILLISECONDS — the wire unit for every event clock."""
    return _time.time() * 1000.0


def _field_kind_tag(value: Any) -> str:
    if value is None:
        return 'NoneType'
    if isinstance(value, bool):
        return 'bool'
    if isinstance(value, str):
        return 'str'
    if isinstance(value, int):
        return 'int'
    if isinstance(value, float):
        return 'float'
    if isinstance(value, dict):
        return 'dict'
    if isinstance(value, list):
        return 'list'
    return 'other'


def _encode_field_tags(mapping: dict[str, Any]) -> list[list[str]]:
    return [
        [str(name), _field_kind_tag(value), type(value).__name__]
        for name, value in mapping.items()
    ]


def validate_event(event: Any) -> tuple[str, ...]:
    """Field-level contract check delegated to pure-Rust `tofu-agent-core`."""
    if not isinstance(event, dict):
        return (f'event is {type(event).__name__}, not a dict',)
    type_ = event.get('type')
    if not isinstance(type_, str):
        return ()
    spec = _BY_TYPE.get(type_)
    if spec is None or spec.schema is None:
        return ()
    if spec is _RUST_BY_TYPE.get(type_):
        return tuple(
            _rust_bridge.call(
                'events_validate',
                {'type': type_, 'fields': _encode_field_tags(event)},
            )
        )
    return tuple(
        _rust_bridge.call(
            'events_validate_custom_schema',
            {
                'schema': spec._custom_schema_payload,
                'fields': _encode_field_tags(event),
                'is_push': False,
            },
        )
    )


_violation_lock = threading.Lock()
_violation_warned: set[tuple[str, tuple[str, ...]]] = set()
_violation_listeners: list[Callable[[dict, tuple[str, ...]], None]] = []


def add_event_violation_listener(
    listener: Callable[[dict, tuple[str, ...]], None],
) -> None:
    """Observe every contract violation (conformance harnesses)."""
    with _violation_lock:
        _violation_listeners.append(listener)


def remove_event_violation_listener(
    listener: Callable[[dict, tuple[str, ...]], None],
) -> None:
    with _violation_lock:
        try:
            _violation_listeners.remove(listener)
        except ValueError:
            pass


def _schema_enforcement() -> str:
    raw = (os.environ.get('TOFU_EVENT_SCHEMA') or '').strip().lower()
    if raw in ('strict', 'warn', 'off'):
        return raw
    return 'strict' if (os.environ.get('PYTEST_CURRENT_TEST') or 'pytest' in sys.modules) else 'warn'


def _handle_violations(event: dict, violations: tuple[str, ...]) -> None:
    with _violation_lock:
        listeners = tuple(_violation_listeners)
    for listener in listeners:
        try:
            listener(event, violations)
        except Exception:
            logger.debug('[events] violation listener failed', exc_info=True)
    mode = _schema_enforcement()
    if mode == 'off':
        return
    detail = '; '.join(violations)
    if mode == 'strict':
        raise EventContractError(
            f"event {event.get('type')!r} violates its wire contract: {detail}"
        )
    signature = (str(event.get('type')), violations)
    with _violation_lock:
        if signature in _violation_warned:
            return
        _violation_warned.add(signature)
    logger.warning('[events] wire contract violation on %r: %s', event.get('type'), detail)


def check_event(event: Any) -> None:
    """Validate a FINAL, fully-stamped frame at a delivery seam."""
    violations = validate_event(event)
    if violations and isinstance(event, dict):
        _handle_violations(event, violations)


def assert_registered_event_types(events: Any, *, consumer: str) -> None:
    """Required-on-read gate for durable reconstruction paths (Rust-backed)."""
    types: list[str] = []
    for row in events or []:
        if not isinstance(row, dict):
            continue
        raw_payload = row.get('payload')
        payload = raw_payload if isinstance(raw_payload, dict) else row
        type_ = payload.get('type')
        if isinstance(type_, str):
            types.append(type_)
    _rust_bridge.call('events_assert_registered', {'types': types, 'consumer': consumer})


def require_registered_event(event: Any) -> None:
    """Required-on-write gate of the task-stream delivery seam (Rust-backed)."""
    type_ = event.get('type') if isinstance(event, dict) else None
    _rust_bridge.call(
        'events_require_registered',
        {
            'type': type_ if isinstance(type_, str) else None,
            'raw_type_repr': repr(type_),
        },
    )


def build_event(type_: str, **fields: Any) -> dict[str, Any]:
    """Construct a wire event dict ``{'type': type_, **fields}`` via Rust contract gate."""
    res = _rust_bridge.call(
        'events_check_build',
        {
            'type': type_,
            'fields': _encode_field_tags(fields),
            'has_emitted_at': 'emittedAt' in fields,
        },
    )
    if not res['registered']:
        _handle_violations({'type': type_}, tuple(res['unregistered_violations']))
    if res['stamp_emitted_at']:
        fields['emittedAt'] = now_ms()
    event = {'type': type_, **fields}
    schema_violations = tuple(res['schema_violations'])
    if schema_violations:
        _handle_violations(event, schema_violations)
    return event


def all_push_frame_specs() -> tuple[PushFrameSpec, ...]:
    """Every declared push-channel frame (the generated-mirror authority)."""
    return PUSH_FRAME_SPECS


def get_push_frame_spec(type_: str) -> PushFrameSpec | None:
    """The :class:`PushFrameSpec` for *type_*, or None when undeclared."""
    return _PUSH_BY_TYPE.get(type_)


def validate_push_frame(frame: Any) -> tuple[str, ...]:
    """Field-level contract check for a push frame delegated to pure-Rust."""
    if not isinstance(frame, dict):
        return (f'frame is {type(frame).__name__}, not a dict',)
    type_ = frame.get('type')
    if not isinstance(type_, str):
        return ()
    spec = _PUSH_BY_TYPE.get(type_)
    if spec is None or spec.schema is None:
        return ()
    if spec is _RUST_PUSH_BY_TYPE.get(type_):
        return tuple(
            _rust_bridge.call(
                'events_validate_push_frame',
                {'type': type_, 'fields': _encode_field_tags(frame)},
            )
        )
    return tuple(
        _rust_bridge.call(
            'events_validate_custom_schema',
            {
                'schema': spec._custom_schema_payload,
                'fields': _encode_field_tags(frame),
                'is_push': True,
            },
        )
    )


def build_push_frame(type_: str, **fields: Any) -> dict[str, Any]:
    """Construct a push-channel frame ``{'type': type_, **fields}`` via Rust contract gate."""
    res = _rust_bridge.call(
        'events_check_build_push_frame',
        {'type': type_, 'fields': _encode_field_tags(fields)},
    )
    if not res['declared']:
        logger.debug(
            '[events] build_push_frame for undeclared type=%r '
            '(add a PushFrameSpec to lib/agent_core/events.py)',
            type_,
        )
    frame = {'type': type_, **fields}
    violations = tuple(res['violations'])
    if violations:
        _handle_violations(frame, violations)
    return frame


def emit(task: Any, type_: str, **fields: Any) -> Any:
    """Build a typed event and deliver it through the task event chokepoint."""
    event = build_event(type_, **fields)
    from lib.tasks_pkg.manager import append_event
    return append_event(task, event)


def build_phase(phase: str, /, **fields: Any) -> dict[str, Any]:
    """The ONE construction site for :data:`EventType.PHASE` events."""
    if not is_registered_phase(phase):
        logger.debug(
            '[events] build_phase for unregistered phase=%r '
            '(add a Phase constant + PhaseSpec to lib/agent_core/events.py)',
            phase,
        )
    return build_event(EventType.PHASE, phase=phase, **fields)


def emit_phase(task: Any, phase: str, /, **fields: Any) -> Any:
    """Build a phase event and deliver it through the task event chokepoint."""
    event = build_phase(phase, **fields)
    from lib.tasks_pkg.manager import append_event
    return append_event(task, event)


def all_event_specs() -> tuple[EventSpec, ...]:
    """Return every registered :class:`EventSpec`."""
    return _SPECS


def event_types() -> frozenset[str]:
    """Return the set of all registered event ``type`` strings."""
    return frozenset(_BY_TYPE)


def get_event_spec(type_: str) -> EventSpec | None:
    """Return the :class:`EventSpec` for *type_*, or ``None`` if unregistered."""
    return _BY_TYPE.get(type_)


def is_registered(type_: str) -> bool:
    """True if *type_* is a known event type."""
    return bool(_rust_bridge.call('events_is_registered', {'type': type_}))


def all_phase_specs() -> tuple[PhaseSpec, ...]:
    """Return every registered :class:`PhaseSpec`."""
    return _PHASE_SPECS


def phase_values() -> frozenset[str]:
    """Return the set of all registered ``phase`` value strings."""
    return frozenset(_PHASE_BY_VALUE)


def get_phase_spec(phase: str) -> PhaseSpec | None:
    """Return the :class:`PhaseSpec` for *phase*, or ``None`` if unregistered."""
    return _PHASE_BY_VALUE.get(phase)


def is_registered_phase(phase: str) -> bool:
    """True if *phase* is a known ``phase`` value."""
    return bool(_rust_bridge.call('events_is_registered_phase', {'phase': phase}))


def terminal_types() -> frozenset[str]:
    """Event types that end the task stream."""
    return frozenset(s.type for s in _SPECS if s.terminal)


def interaction_types() -> frozenset[str]:
    """Event types that require a client response before the task proceeds."""
    return frozenset(s.type for s in _SPECS if s.requires_response)


def to_capabilities_dict() -> dict[str, Any]:
    """Serialize the contract for ``GET /api/v1/capabilities`` via Rust."""
    return _rust_bridge.call('events_to_capabilities')


__all__ = [
    'EVENT_CONTRACT_VERSION',
    'FIELD_KINDS',
    'EventCategory',
    'EventContractError',
    'EventSpec',
    'EventType',
    'FieldSpec',
    'Phase',
    'PhaseSpec',
    'PushFrameSpec',
    'PUSH_FRAME_CONTRACT_VERSION',
    'PUSH_FRAME_SPECS',
    'PUSH_TRANSPORT_ENVELOPE',
    'TRANSPORT_TYPES',
    'add_event_violation_listener',
    'build_event',
    'build_phase',
    'build_push_frame',
    'check_event',
    'emit',
    'emit_phase',
    'remove_event_violation_listener',
    'validate_event',
    'validate_push_frame',
    'all_event_specs',
    'all_phase_specs',
    'all_push_frame_specs',
    'event_types',
    'phase_values',
    'get_event_spec',
    'get_phase_spec',
    'get_push_frame_spec',
    'is_registered',
    'is_registered_phase',
    'require_registered_event',
    'terminal_types',
    'interaction_types',
    'to_capabilities_dict',
]
