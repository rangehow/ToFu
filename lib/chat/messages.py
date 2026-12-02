"""Resolve conversation references used while building a human input turn."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def resolve_conv_refs(conv_refs, *, user_id):
    """Expand ``{id, title}`` references into bounded conversation text."""
    if not conv_refs:
        return []
    from lib.conv_ref import get_conversation
    from lib.identity import require_user_id

    owner_user_id = require_user_id(user_id, context='resolve conversation references')
    requests = _tail_call(
        'chat.extract_conv_ref_requests',
        {'conv_refs': list(conv_refs)},
        sanitize=True,
        strict=False,
    )
    results = []
    for ref in requests:
        ref_id, ref_title = ref['id'], ref['title']
        try:
            resolved_text = get_conversation(
                conversation_id=ref_id, include_tool_details=False, user_id=owner_user_id)
        except Exception as exc:
            logger.warning("[Send] Failed to resolve conv ref %s: %s", ref_id[:12], exc)
            resolved_text = f"[Error loading conversation: {exc}]"
        results.append({"id": ref_id, "title": ref_title, "text": resolved_text})
    logger.info("[Send] Resolved %d conv refs", len(results))
    return results


__all__ = ["resolve_conv_refs"]
