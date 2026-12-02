"""Shared wire and domain limits for owner-bound human gates (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call

MAX_HUMAN_GATE_REQUEST_ID_LENGTH = 256
MAX_HUMAN_GATE_RESPONSE_LENGTH = 8000


def _hg_call(op: str, payload: dict):
    try:
        return _rust_call(op, payload, sanitize=True, strict=False)
    except RustRpcError as exc:
        if exc.error_type == 'BadRequest':
            from lib.error_envelope import BadRequest
            raise BadRequest(exc.message, field=exc.extra.get('field')) from None
        raise


def require_human_gate_request_id(value: object, *, field: str) -> str:
    return str(_hg_call('human_gate.require_request_id', {
        'value': value, 'field': str(field),
    }))


def require_declared_choice_response(question_round: object, response: str) -> str:
    qr = dict(question_round) if isinstance(question_round, Mapping) else question_round
    return _hg_call('human_gate.require_declared_choice', {
        'question_round': qr, 'response': response,
    })


def answered_guidance_round(question: dict, response: str, command_id: str) -> dict:
    return dict(_hg_call('human_gate.answered_guidance_round', {
        'question': question, 'response': str(response), 'command_id': str(command_id),
    }))


def preserve_guidance_answers(previous: dict, candidate: dict) -> dict:
    return dict(_hg_call('human_gate.preserve_guidance_answers', {
        'previous': previous, 'candidate': candidate,
    }))


__all__ = [
    'MAX_HUMAN_GATE_REQUEST_ID_LENGTH',
    'MAX_HUMAN_GATE_RESPONSE_LENGTH',
    'require_human_gate_request_id',
    'require_declared_choice_response',
]
