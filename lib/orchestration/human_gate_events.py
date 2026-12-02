"""Canonical event constructors for orchestration human-gate lifecycle (Rust-backed)."""

from __future__ import annotations

from typing import Literal

from lib.orchestration._rust_bridge import call as _rust_call

HumanGateResolution = Literal['approved', 'rejected', 'answered', 'cancelled']


def human_gate_notify_event(
    *, node_id: object, name: object, prompt: object,
) -> dict:
    return _rust_call('events.human_gate_notify', {
        'node_id': node_id, 'name': name, 'prompt': prompt,
    })


def human_gate_request_event(
    *, node_id: object, name: object, mode: object,
    prompt: object, request_id: object,
) -> dict:
    return _rust_call('events.human_gate_request', {
        'node_id': node_id, 'name': name, 'mode': mode,
        'prompt': prompt, 'request_id': request_id,
    })


def human_gate_resolved_event(
    *, node_id: object, mode: object, request_id: object,
    resolution: HumanGateResolution, approved: bool | None = None,
    answer: object | None = None,
) -> dict:
    return _rust_call('events.human_gate_resolved', {
        'node_id': node_id, 'mode': mode, 'request_id': request_id,
        'resolution': resolution, 'approved': approved, 'answer': answer,
    })


__all__ = [
    'HumanGateResolution', 'human_gate_notify_event',
    'human_gate_request_event', 'human_gate_resolved_event',
]
