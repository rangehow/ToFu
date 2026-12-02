"""lib/tasks_pkg/segments/_types.py — closed vocabulary constants (Rust-backed)."""

from __future__ import annotations

from lib.conversation_sync.generated_contract import OPENAPI_SCHEMAS
from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

SEG_THINKING = 'thinking'
SEG_TEXT = 'text'
SEG_TOOL_USE = 'tool_use'
SEG_TOOL_RESULT = 'tool_result'
SEG_SYSTEM_NOTE = 'system_note'

NOTE_INTENT_STALL = 'intent-stall'
NOTE_TODO_CONTINUATION = 'todo-continuation'
NOTE_SYSTEM_INTERVENTION = 'system-intervention'

_NOTE_PROPERTIES = OPENAPI_SCHEMAS['TurnSystemNoteSegment']['properties']
NOTE_KINDS = frozenset(_NOTE_PROPERTIES['noteKind']['enum'])
NOTE_ACTIONS = frozenset(_NOTE_PROPERTIES['action']['enum'])
NOTE_REASON_LIMIT = _NOTE_PROPERTIES['reason']['maxLength']
NOTE_TEXT_LIMIT = _NOTE_PROPERTIES['text']['maxLength']

SYNTHETIC_INBOX_MARKERS = (
    '_inboxInject',
    '_peerInject',
    '_userSteerInject',
    '_stallNudge',
    '_programSynthetic',
)


def is_synthetic_inbox_round(round_dict) -> bool:
    """True iff ``round_dict`` is a frontend display-only inbox-inject row."""
    if not isinstance(round_dict, dict):
        return False
    return bool(
        _rust_bridge.call(
            'segments.is_synthetic_inbox_round',
            {'round': round_dict},
            sanitize=True,
        )
    )


CONTINUATION_PROSE_FIELD = '_continuation_prose'
INJECTED_NOTES_FIELD = '_injected_notes'

RESUMABLE_FINISH_REASONS = frozenset({
    'interrupted',
    'server_offline',
    'premature_close',
    'length',
    'aborted',
})

LIVE_ROUND_STATUSES = frozenset({
    'queued',
    'searching',
    'executing',
    'pending_approval',
    'awaiting_human',
    'awaiting_stdin',
})
