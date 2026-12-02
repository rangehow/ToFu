"""Canonical runtime-event contract for orchestration producers/consumers (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.run_status import (
    CONTINUITY_EVENT_TYPES as CONTINUITY_EVENT_TYPES,
    CONTINUITY_ELECTION_CLOSED_EVENT_TYPES as CONTINUITY_ELECTION_CLOSED_EVENT_TYPES,
    CONTINUITY_RESTART_ERROR as CONTINUITY_RESTART_ERROR,
)
from lib.orchestration.wire_formats import EVENTS_FORMAT as EVENT_SCHEMA

EXECUTION_JOURNAL_EVENT_TYPES = (
    'execution_journal_start', 'execution_journal_ready',
    'execution_effect_prepared', 'execution_effect_started', 'execution_effect_completed',
    'execution_account_frontier',
)

EVENT_PREVIEW_CHARS = 200
EVENT_TIMELINE_PREVIEW_CHARS = 120
_EVENT_SPECS: dict[str, dict] = _rust_call('events.runtime_event_contract', {})['types']


def runtime_event_contract() -> dict:
    return _rust_call('events.runtime_event_contract', {})


def runtime_event_contract_schema() -> dict:
    return _rust_call('events.runtime_event_contract_schema', {})


def event_preview(value: object) -> str:
    return _rust_call('events.event_preview', {'value': value})


def event_spec(event_type: str) -> dict | None:
    return _rust_call('events.event_spec', {'event_type': str(event_type or '')})


def is_durable_event(event_type: str) -> bool:
    return _rust_call('events.is_durable_event', {'event_type': str(event_type or '')})


def event_run_status(event_type: str) -> str:
    return _rust_call('events.event_run_status', {'event_type': str(event_type or '')})


def event_gate_effect(event_type: str) -> str:
    return _rust_call('events.event_gate_effect', {'event_type': str(event_type or '')})


def live_event_projection(event: dict) -> dict:
    return _rust_call('events.live_event_projection', {'event': event})
