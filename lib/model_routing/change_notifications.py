"""Owner-scoped change signals for model-routing authority commits."""

from __future__ import annotations

import json
import os
import tempfile

from lib.log import get_logger

logger = get_logger(__name__)
MODEL_ROUTING_PUSH_TASK_ID = "__model_routing__"


def _require_positive_user_id(user_id: int) -> None:
    if isinstance(user_id, bool) or not isinstance(user_id, int) or user_id < 1:
        raise ValueError("user_id must be a positive integer")


def notify_model_routing_changed(*, user_id: int, rev=None) -> None:
    """Publish one best-effort, owner-scoped model-routing wake hint."""
    _require_positive_user_id(user_id)
    try:
        from lib.agent_core.events import build_push_frame
        from lib.agent_core.push import push_event

        frame_fields: dict[str, int] = {"userId": user_id}
        if rev is not None:
            try:
                revision = int(rev)
            except (TypeError, ValueError):
                logger.debug("[ModelRoutingNotify] non-int rev=%r dropped", rev)
            else:
                if revision > 0:
                    frame_fields["rev"] = revision
        push_event("notify", MODEL_ROUTING_PUSH_TASK_ID, build_push_frame("model_routing.changed", **frame_fields), user_id=user_id)
    except Exception as exc:
        logger.debug("[ModelRoutingNotify] push skipped: %s", exc)


def model_routing_secrets_stamp_path(*, user_id: int) -> str:
    """Per-owner stamp file replaced whenever that owner's secrets may change."""
    _require_positive_user_id(user_id)
    from lib.config_dir import config_path
    return config_path(f"model_routing_secrets.{user_id}.stamp")


def model_routing_secrets_stamp_identity(*, user_id: int):
    """Stat identity of an owner's change stamp, or None when never written."""
    try:
        stat = os.stat(model_routing_secrets_stamp_path(user_id=user_id))
    except OSError:
        return None
    return (stat.st_ino, stat.st_size, stat.st_mtime_ns)


def mark_model_routing_secrets_changed(*, user_id: int, rev=None) -> None:
    """Atomically replace the owner's stamp, so every process sees a new inode."""
    path = model_routing_secrets_stamp_path(user_id=user_id)
    tmp = None
    try:
        directory = os.path.dirname(path)
        os.makedirs(directory, exist_ok=True)
        fd, tmp = tempfile.mkstemp(prefix=".model_routing_secrets.", dir=directory)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump({"owner_user_id": user_id, "revision": rev}, handle)
        os.replace(tmp, path)
        tmp = None
    except OSError as exc:
        logger.error("[ModelRoutingNotify] secrets stamp write failed: %s", type(exc).__name__)
    finally:
        if tmp is not None:
            try:
                os.remove(tmp)
            except OSError:
                pass


__all__ = [
    "MODEL_ROUTING_PUSH_TASK_ID", "mark_model_routing_secrets_changed",
    "model_routing_secrets_stamp_identity", "model_routing_secrets_stamp_path",
    "notify_model_routing_changed",
]
