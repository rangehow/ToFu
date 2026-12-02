"""Closed policy inventory for automatic conversational context (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass
from types import MappingProxyType
from typing import Literal

from ._models import ContextBlock
from lib.memory.working_facts.contract import limit as working_fact_limit
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

NOTE_TONES = ('ok', 'warn', 'err', 'info')
NoteTone = Literal['ok', 'warn', 'err', 'info']


@dataclass(frozen=True)
class NotePresentation:
    """Human-facing rendering contract for one displayable note reason."""
    label_key: str
    tone: NoteTone = 'info'
    fallback: str = ''
    glyph: str = ''


@dataclass(frozen=True)
class InjectionSpec:
    id: str
    source: str
    necessity: str
    trigger: str
    lane: Literal['block', 'event', 'inbox', 'bootstrap', 'telemetry'] = 'block'
    authority: str = 'workflow'
    stability: str = 'turn'
    lifecycle: str = 'task'
    priority: int = 10
    max_tokens: int | None = None
    layer: str = 'hot_tail'
    required: bool = False
    global_budget_policy: Literal['fit', 'omit'] = 'fit'
    note_kind: str = ''
    placement: Literal['tail', 'system'] = 'tail'
    presentation: NotePresentation | None = None
    group_context: bool = True
    provenance_field: str = ''
    silent_absence_reasons: tuple[str, ...] = ()


def _hydrate_presentation(raw: dict | None) -> NotePresentation | None:
    if not isinstance(raw, dict):
        return None
    return NotePresentation(
        label_key=str(raw['label_key']),
        tone=raw['tone'],
        fallback=str(raw.get('fallback') or ''),
        glyph=str(raw.get('glyph') or ''),
    )


def _load_registry() -> tuple[tuple[InjectionSpec, ...], NotePresentation]:
    data = _rust_call('context.registry_specs', {
        'working_facts_max_tokens': working_fact_limit('contextTokens'),
    })
    specs = tuple(
        InjectionSpec(
            id=str(item['id']),
            source=str(item['source']),
            necessity=str(item['necessity']),
            trigger=str(item['trigger']),
            lane=item['lane'],
            authority=str(item['authority']),
            stability=str(item['stability']),
            lifecycle=str(item['lifecycle']),
            priority=int(item['priority']),
            max_tokens=item['max_tokens'],
            layer=str(item['layer']),
            required=bool(item['required']),
            global_budget_policy=item['global_budget_policy'],
            note_kind=str(item['note_kind']),
            placement=item['placement'],
            presentation=_hydrate_presentation(item.get('presentation')),
            group_context=bool(item['group_context']),
            provenance_field=str(item['provenance_field']),
            silent_absence_reasons=tuple(item.get('silent_absence_reasons') or ()),
        )
        for item in data['specs']
    )
    session_pres = _hydrate_presentation(data['session_context_presentation'])
    assert session_pres is not None
    return specs, session_pres


_SPECS, _SESSION_CONTEXT_PRESENTATION = _load_registry()
INJECTION_REGISTRY = MappingProxyType({spec.id: spec for spec in _SPECS})
if len(INJECTION_REGISTRY) != len(_SPECS):
    raise ValueError('Duplicate context injection policy ID')


def injection_spec(injection_id: str) -> InjectionSpec:
    """Unknown production IDs fail closed rather than silently bypass policy."""
    return INJECTION_REGISTRY[injection_id]


def context_block(injection_id: str, content: str, *, instance: str = '',
                  reason: str = '', provenance: dict | None = None,
                  observed_at_ms: int = 0, world_version: str = '',
                  recovery_handle: str = '') -> ContextBlock:
    spec = injection_spec(injection_id)
    if spec.lane != 'block':
        raise ValueError(f'{injection_id} is not a snapshot block')
    if instance and not _rust_call('context.validate_instance', {'instance': instance}):
        raise ValueError('Invalid context instance identity')
    return ContextBlock(
        id=spec.id + ('_' + instance if instance else ''), source=spec.source,
        content=content or '', authority=spec.authority, placement=spec.placement,
        stability=spec.stability, lifecycle=spec.lifecycle, priority=spec.priority,
        max_tokens=spec.max_tokens, layer=spec.layer, required=spec.required,
        suppressed_reason=reason, provenance=provenance or {},
        observed_at_ms=observed_at_ms, world_version=world_version,
        recovery_handle=recovery_handle,
    )


def block_spec(block_id: str) -> InjectionSpec | None:
    """Resolve registered snapshot identities; custom renderer inputs stay pure."""
    spec = INJECTION_REGISTRY.get(block_id)
    if spec:
        return spec
    for prefix in ('project_path_change', 'tool_catalog_delta', 'modified_files', 'project_scoped_rules'):
        if block_id.startswith(prefix + '_'):
            return INJECTION_REGISTRY[prefix]
    return None


def _validate_presentations() -> None:
    """Fail closed on a malformed presentation contract at import time."""
    declared = [(spec.id, spec.presentation) for spec in _SPECS]
    declared.append(('session_context_committed', _SESSION_CONTEXT_PRESENTATION))
    for reason, presentation in declared:
        if presentation is None:
            continue
        if presentation.tone not in NOTE_TONES:
            raise ValueError(
                f'{reason}: presentation tone {presentation.tone!r} not in {NOTE_TONES}')
        if not presentation.label_key.startswith('systemNote.reason'):
            raise ValueError(
                f'{reason}: presentation label_key {presentation.label_key!r} '
                'must be a systemNote.reason* i18n key')
        if not (presentation.glyph.isidentifier() and presentation.glyph[:1].islower()):
            raise ValueError(
                f'{reason}: presentation glyph {presentation.glyph!r} must name a '
                'shared frontend icon')


_validate_presentations()


def note_presentations() -> dict[str, NotePresentation]:
    """Read-only reason-id -> presentation map for the contract generator."""
    presentations = {spec.id: spec.presentation for spec in _SPECS
                     if spec.presentation is not None}
    presentations['session_context_committed'] = _SESSION_CONTEXT_PRESENTATION
    return presentations


def note_display_policies() -> dict[str, dict]:
    """Display taxonomy, including legacy repair, derived from source lanes."""
    return dict(_rust_call('context.note_display_policies', {}))
