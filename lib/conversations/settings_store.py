"""Owner-scoped conversation-settings mutations over the storage authority."""
from __future__ import annotations

import copy
from typing import Any, Callable

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
_MAX_CAS_ATTEMPTS = 8


def _publish_after_settings_write(conversation_id: str, user_id: int, notify: bool) -> None:
    if not notify:
        return
    try:
        from lib.conversations.change_notifications import notify_conv_changed
        notify_conv_changed(conversation_id, rev=None, user_id=user_id)
    except Exception as exc:
        logger.warning("[SettingsStore] change notification failed conv=%s: %s", conversation_id, exc)


def _command_id(conversation_id: str, user_id: int, before: dict, after: dict) -> str:
    return _rb.invoke("conversations_ext", "settings_command_id",
                      conversation_id=conversation_id, user_id=int(user_id), before=before, after=after)


def update_conversation_settings(conv_id: str, mutate: Callable[[dict], Any], *,
                                 user_id: int, notify: bool = True) -> dict | None:
    if not isinstance(conv_id, str) or not conv_id.strip():
        return None
    if isinstance(user_id, bool) or not isinstance(user_id, int) or user_id < 1:
        raise ValueError("user_id must be a positive integer")
    if not callable(mutate):
        raise TypeError("mutate must be callable")
    from lib.storage import get_storage_client
    client, cid = get_storage_client(write=True), conv_id.strip()
    for _ in range(_MAX_CAS_ATTEMPTS):
        doc = client.query("conversation.get", {"conv_id": cid, "user_id": user_id, "derive_messages": False})
        if not doc:
            return None
        raw = (doc.get("metadata") or {}).get("settings") or {}
        if not isinstance(raw, dict):
            raise RuntimeError("conversation settings projection is malformed")
        before, after = copy.deepcopy(raw), copy.deepcopy(raw)
        if mutate(after) is False or after == before:
            return after
        res = client.command("conversation.settings.update", {
            "conv_id": cid, "user_id": user_id, "updates": after, "replace": True, "expected_settings": before,
        }, _command_id(cid, user_id, before, after))
        if res.get("missing"):
            return None
        if res.get("applied"):
            _publish_after_settings_write(cid, user_id, notify)
            return after
    logger.warning("[SettingsStore] settings contention exceeded %d attempts conv=%s", _MAX_CAS_ATTEMPTS, cid)
    return None


def set_conversation_settings(conv_id: str, updates: dict, *, user_id: int, notify: bool = True) -> dict | None:
    if not isinstance(updates, dict):
        raise TypeError("updates must be a dict")
    return update_conversation_settings(conv_id, lambda s: s.update(copy.deepcopy(updates)), user_id=user_id, notify=notify)


__all__ = ["update_conversation_settings", "set_conversation_settings"]
