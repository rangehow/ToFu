"""Conversation application workspace policy, not agent-kernel defaults.

Path derivation, workspace resolution, and binding verification execute in
`packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from collections.abc import Mapping
import os
from pathlib import Path
import stat
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.error_envelope import BadRequest
from lib.identity import require_user_id
from runtime_path_policy import get_runtime_base

WORKSPACE_CONFIG_KEY = "_conversationWorkspace"


def _workspace_path(conversation_id: str, owner_user_id: int) -> Path:
    if not isinstance(conversation_id, str):
        raise BadRequest(
            "A bounded conversation identity is required for a workspace",
            field="conversationId",
        )
    res = _rb.call("workspace", {
        "action": "workspace_path",
        "runtime_base": str(get_runtime_base()),
        "conversation_id": conversation_id,
        "owner_user_id": int(owner_user_id),
    })
    if not res["ok"]:
        raise BadRequest(res["message"], field=res["field"])
    return Path(res["path"])


def is_conversation_workspace(path: Any, conversation_id: str, owner_user_id: int) -> bool:
    if not isinstance(path, str) or not path or not isinstance(conversation_id, str):
        return False
    return bool(_rb.call("workspace", {
        "action": "is_conversation_workspace",
        "path": path,
        "runtime_base": str(get_runtime_base()),
        "conversation_id": conversation_id,
        "owner_user_id": int(owner_user_id),
    }))


def resolve_workspace_config(
    config: Mapping[str, Any], conversation_id: str, user_id: Any,
) -> dict[str, Any]:
    result = dict(config)
    from lib.tasks_pkg.chat_mode import normalize_chat_mode

    chat_active = normalize_chat_mode(result) is not None
    keys = (
        "project_remote", "tools", "_explicitToolSchemas", "_projectDispatchAdmission",
        "projectPath", "projectPaths", "readOnlyPaths",
    )
    probe = {k: _rb.encode_for_validation(result[k]) for k in keys if k in result}
    res = _rb.call("workspace", {
        "action": "resolve_workspace_config",
        "config": probe,
        "conversation_id": conversation_id if isinstance(conversation_id, str) else "",
        "owner_user_id": None,
        "runtime_base": str(get_runtime_base()),
        "chat_mode_active": chat_active,
    })
    if res["status"] == "needs_owner":
        owner = require_user_id(user_id, context="conversation workspace")
        if not isinstance(conversation_id, str):
            raise BadRequest(
                "A bounded conversation identity is required for a workspace",
                field="conversationId",
            )
        res = _rb.call("workspace", {
            "action": "resolve_workspace_config",
            "config": probe,
            "conversation_id": conversation_id,
            "owner_user_id": owner,
            "runtime_base": str(get_runtime_base()),
            "chat_mode_active": chat_active,
        })
    if res["status"] == "bad_request":
        raise BadRequest(res["message"], field=res.get("field"))
    for k in ("projectPath", "projectPaths", "readOnlyPaths", WORKSPACE_CONFIG_KEY):
        if k in res["config"]:
            result[k] = res["config"][k]
    return result


def provision_workspace(task: Mapping[str, Any]) -> bool:
    if task.get("_transientRuntime"):
        return False
    config = task.get("config") or {}
    if config.get(WORKSPACE_CONFIG_KEY) is None:
        return False
    from lib.tasks_pkg.manager import task_user_id

    owner = require_user_id(task_user_id(task), context="managed workspace admission")
    conversation_id = str(task.get("convId") or "")
    probe = {
        k: _rb.encode_for_validation(config[k])
        for k in (WORKSPACE_CONFIG_KEY, "projectPath", "projectPaths", "readOnlyPaths")
        if k in config
    }
    res = _rb.call("workspace", {
        "action": "verify_workspace_binding",
        "config": probe,
        "runtime_base": str(get_runtime_base()),
        "conversation_id": conversation_id,
        "owner_user_id": owner,
        "aborted": bool(task.get("aborted")),
    })
    if not res["ok"]:
        kind = res["kind"]
        if kind.startswith("bad_request:"):
            raise BadRequest(res["message"], field=kind.split(":", 1)[1])
        raise PermissionError(res["message"])
    path = Path(res["path"])
    base = Path(get_runtime_base())
    if os.name == "posix":
        fd = os.open(base, os.O_RDONLY | os.O_DIRECTORY)
        try:
            for component in path.relative_to(base).parts:
                try:
                    os.mkdir(component, mode=0o700, dir_fd=fd)
                except FileExistsError:
                    pass
                next_fd = os.open(component, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                os.close(fd)
                fd = next_fd
        finally:
            os.close(fd)
    else:
        current = base
        for component in path.relative_to(base).parts:
            current /= component
            current.mkdir(mode=0o700, exist_ok=True)
            info = current.lstat()
            if (
                not stat.S_ISDIR(info.st_mode)
                or current.is_symlink()
                or getattr(info, "st_file_attributes", 0)
                & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
            ):
                raise PermissionError("Managed workspace path is not a plain directory")
    return True
