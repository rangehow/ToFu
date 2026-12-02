"""Pure presentation of durable background-command completion evidence (pure-Rust backed)."""

from __future__ import annotations

from typing import Any, Mapping

from lib._core_lib_rust_bridge import call as _rust_call


def _bg_preview_limits() -> tuple[int, int]:
    from lib.conversation_sync.generated_contract import OPENAPI_SCHEMAS

    props = OPENAPI_SCHEMAS['BackgroundCommandCompletion']['properties']
    return int(props['command']['maxLength']), int(props['resultPreview']['maxLength'])


def bounded_completion_preview(metadata: Mapping[str, Any]) -> dict[str, Any]:
    """Bound display text without repairing identity, status, or malformed types."""
    cmd_lim, prev_lim = _bg_preview_limits()
    return dict(
        _rust_call(
            'bg.bounded_completion_preview',
            {
                'metadata': dict(metadata),
                'command_limit': cmd_lim,
                'preview_limit': prev_lim,
            },
            sanitize=True,
            strict=False,
        )
    )


def bound_projection_completion_previews(projection: dict[str, Any]) -> None:
    """Copy nested display metadata; never mutate durable input or model text."""
    if 'backgroundCommand' not in projection and '_bgCommandInjects' not in projection:
        return
    cmd_lim, prev_lim = _bg_preview_limits()
    subset: dict[str, Any] = {}
    if 'backgroundCommand' in projection:
        subset['backgroundCommand'] = projection['backgroundCommand']
    if '_bgCommandInjects' in projection:
        subset['_bgCommandInjects'] = projection['_bgCommandInjects']
    updated = _rust_call(
        'bg.bound_projection_completion_previews',
        {
            'projection': subset,
            'command_limit': cmd_lim,
            'preview_limit': prev_lim,
        },
        sanitize=True,
        strict=False,
    )
    if 'backgroundCommand' in updated:
        projection['backgroundCommand'] = updated['backgroundCommand']
    if '_bgCommandInjects' in updated:
        projection['_bgCommandInjects'] = updated['_bgCommandInjects']


def background_command_injection_record(
    event: Mapping[str, Any],
    *,
    attempt_id: str,
) -> dict[str, Any]:
    """Build one retry-stable receipt; queue IDs identify delivery, not execution."""
    return dict(
        _rust_call(
            'bg.injection_record',
            {'event': dict(event) if isinstance(event, Mapping) else event, 'attempt_id': str(attempt_id)},
            sanitize=True,
            strict=False,
        )
    )


def command_result_status(result: str) -> dict[str, Any]:
    """Extract only the executor's terminal trailer, never arbitrary stdout."""
    return dict(_rust_call('bg.command_result_status', {'result': result}, strict=False))


def completion_outcome(metadata: Mapping[str, Any]) -> dict[str, Any]:
    """Only producer-stamped exit evidence survives; completion alone is neutral."""
    return dict(
        _rust_call(
            'bg.completion_outcome',
            {'metadata': dict(metadata)},
            sanitize=True,
            strict=False,
        )
    )


def background_command_completion(payload: Mapping[str, Any]) -> dict[str, Any] | None:
    """Project explicit producer metadata; never infer success from output text."""
    cmd_lim, prev_lim = _bg_preview_limits()
    return _rust_call(
        'bg.background_command_completion',
        {
            'payload': dict(payload),
            'command_limit': cmd_lim,
            'preview_limit': prev_lim,
        },
        sanitize=True,
        strict=False,
    )


def normalize_handoff_round(round_record: dict[str, Any]) -> dict[str, Any]:
    """Read-compatibility for pre-ID automatic handoffs; never parse in the UI."""
    if round_record.get('toolName') not in {'run_command', 'code_exec'}:
        return round_record
    if not isinstance(round_record.get('results'), list):
        return round_record
    return dict(
        _rust_call(
            'bg.normalize_handoff_round',
            {'round_record': dict(round_record)},
            sanitize=True,
            strict=False,
        )
    )
