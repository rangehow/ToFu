"""lib/memory/user_profile — structured personal-preference profile facade."""

from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

from lib.memory.user_profile._paths import (  # noqa: E402,F401
    _pending_path, _sanitize_scope, _server_memories_dir,
    context_changes_path, context_path, profile_path, resolve_profile_scope,
)
from lib.memory.user_profile._context import (  # noqa: E402,F401
    CONTEXT_STATUS_REASONS, CONTEXT_STATUSES, CONTEXT_TYPES,
    ContextConflictError, ContextValidationError,
    context_char_count, context_markdown, context_status, context_transaction,
    create_context_item, delete_context_item, deleted_context_items,
    is_active_context_item, load_context, save_context_items,
    undo_context_change, undo_legacy_context_inheritance, update_context_item,
)
from lib.memory.user_profile._io import (  # noqa: E402,F401
    _CORE_HEADERS, _PROFILE_DETAIL_MARKER, _PROFILE_MARKER,
    load_profile, parse_items, profile_char_count,
    save_items, save_profile, serialize_items,
)
from lib.memory.user_profile._render import (  # noqa: E402,F401
    DELEGATION_BOUND, PROFILE_TRUST_CLASSES, USAGE_RULE,
    context_ids_for_event, context_items_for_event,
    profile_body, profile_items, profile_summary_for_event, render_profile_block,
)
from lib.memory.user_profile._mutate import (  # noqa: E402,F401
    _DEFAULT_HEADER, apply_new_preference, apply_reinforcement,
)
from lib.memory.user_profile._pending import (  # noqa: E402,F401
    load_pending, resolve_pending, stage_pending,
)

__all__ = [
    'resolve_profile_scope', 'profile_path', 'context_path', 'context_changes_path',
    'CONTEXT_TYPES', 'CONTEXT_STATUSES', 'CONTEXT_STATUS_REASONS',
    'is_active_context_item', 'undo_legacy_context_inheritance',
    'ContextValidationError', 'ContextConflictError',
    'load_context', 'context_status', 'context_transaction', 'context_markdown',
    'context_char_count', 'save_context_items', 'create_context_item',
    'update_context_item', 'delete_context_item', 'deleted_context_items',
    'undo_context_change', 'load_profile', 'save_profile', 'profile_char_count',
    'DELEGATION_BOUND', 'PROFILE_TRUST_CLASSES', 'USAGE_RULE',
    'profile_body', 'profile_items', 'render_profile_block',
    'context_ids_for_event', 'context_items_for_event', 'profile_summary_for_event',
    'apply_reinforcement', 'apply_new_preference',
    'parse_items', 'serialize_items', 'save_items',
    'load_pending', 'stage_pending', 'resolve_pending',
]
