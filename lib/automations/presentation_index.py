"""Identity-only index for producer-bound task time outputs (Rust-backed)."""

from lib.billing import _rust_bridge


def presentation_prefix(owner_prefix, conversation_id, attempt_id=''):
    return _rust_bridge.call(
        'auto_presentation_prefix',
        {
            'owner_prefix': owner_prefix,
            'conversation_id': conversation_id,
            'attempt_id': attempt_id,
        },
        strict=True,
    )


def validate_target(event, attempt):
    _rust_bridge.call(
        'auto_presentation_validate_target',
        {'event': event, 'attempt': attempt},
        strict=True,
    )


def completed_presentations(previous, run):
    items = _rust_bridge.call(
        'auto_completed_presentations',
        {'previous': previous, 'run': run},
        strict=True,
    )
    yield from items
