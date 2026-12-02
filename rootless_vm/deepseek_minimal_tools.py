"""DeepSeek Harness Minimal-compatible tools over a Harbor environment."""

from __future__ import annotations

import asyncio
import secrets
import tempfile
import time
from pathlib import Path, PurePosixPath
from typing import Any

from harbor.environments.base import BaseEnvironment
from serverctl_pkg._rust_bridge import call as _rust_call

from rootless_vm.host_paths import private_temporary_root

_SCHEMA = _rust_call("rootless_vm_minimal_tools_schema")
MAX_OUTPUT_CHARS: int = int(_SCHEMA["max_output_chars"])
MAX_EDIT_FILE_BYTES: int = int(_SCHEMA["max_edit_file_bytes"])
TRUNCATED_MESSAGE: str = str(_SCHEMA["truncated_message"])
SHELL_RESET_MESSAGE: str = str(_SCHEMA["shell_reset_message"])
BASH_DESCRIPTION: str = str(_SCHEMA["bash_description"])
EDITOR_DESCRIPTION: str = str(_SCHEMA["editor_description"])
BASH_TOOL: dict[str, Any] = dict(_SCHEMA["bash_tool"])
STR_REPLACE_EDITOR_TOOL: dict[str, Any] = dict(_SCHEMA["str_replace_editor_tool"])
MINIMAL_TOOLS: list[dict[str, Any]] = list(_SCHEMA["minimal_tools"])
_TOOL_SCHEMA_DIGEST: str = str(_SCHEMA["digest"])


def _maybe_truncate(content: str) -> str:
    return str(_rust_call("rootless_vm_minimal_tools_text", {"action": "maybe_truncate", "content": content}))


def _ansi_c_quote(value: str) -> str:
    return str(_rust_call("rootless_vm_minimal_tools_text", {"action": "ansi_c_quote", "value": value}))


class PersistentBash:
    """One owner-scoped persistent Bash session inside the task container."""

    def __init__(self, environment: BaseEnvironment, *, timeout_sec: int = 300, poll_interval_sec: float = 0.25) -> None:
        self._environment = environment
        self._timeout_sec = max(1, min(1800, int(timeout_sec)))
        self._poll_interval_sec = max(0.05, float(poll_interval_sec))
        self._token = secrets.token_hex(16)
        self._root = PurePosixPath(f"/tmp/deepseek-minimal-bash-{self._token}")
        self._started, self._lock = False, asyncio.Lock()

    @property
    def root(self) -> PurePosixPath:
        return self._root

    async def _start(self) -> None:
        cmd = _rust_call("rootless_vm_minimal_bash_cmd", {"action": "start", "root": str(self._root)})["command"]
        res = await self._environment.exec(cmd, timeout_sec=10)
        if res.return_code != 0:
            raise RuntimeError(f"could not start persistent bash: {(res.stderr or res.stdout or 'no output')[-2000:]}")
        self._started = True

    async def _status(self, end_marker: str) -> int | None:
        cmd = _rust_call("rootless_vm_minimal_bash_cmd", {"action": "status_cmd", "root": str(self._root), "end_marker": end_marker})["command"]
        res = await self._environment.exec(cmd, timeout_sec=10)
        return _rust_call("rootless_vm_minimal_bash_cmd", {"action": "parse_status", "return_code": res.return_code, "stdout": res.stdout or "", "end_marker": end_marker})["status"]

    async def _shell_alive(self) -> bool:
        cmd = _rust_call("rootless_vm_minimal_bash_cmd", {"action": "alive_cmd", "root": str(self._root)})["command"]
        return (await self._environment.exec(cmd, timeout_sec=10)).return_code == 0

    async def _capture(self, start_marker: str, end_marker: str) -> str:
        cmd = _rust_call("rootless_vm_minimal_bash_cmd", {"action": "capture_cmd", "root": str(self._root), "start_marker": start_marker, "end_marker": end_marker})["command"]
        res = await self._environment.exec(cmd, timeout_sec=20)
        return str(_rust_call("rootless_vm_minimal_bash_cmd", {"action": "format_capture", "stdout": res.stdout or ""})["rendered"])

    async def _reset(self) -> None:
        if self._started:
            await self._environment.exec(_rust_call("rootless_vm_minimal_bash_cmd", {"action": "reset_cmd", "root": str(self._root)})["command"], timeout_sec=10)
            self._started = False

    async def run(self, command: str) -> str:
        plan = _rust_call("rootless_vm_minimal_bash_cmd", {"action": "prepare_run", "root": str(self._root), "command": command, "nonce": secrets.token_hex(16)}, sanitize=True)
        async with self._lock:
            if not self._started:
                await self._start()
            with tempfile.TemporaryDirectory(prefix="deepseek-minimal-command-", dir=private_temporary_root()) as temp:
                local = Path(temp) / "command.sh"
                local.write_text(plan["wrapper"], encoding="utf-8")
                local.chmod(0o600)
                await self._environment.upload_file(local, plan["command_file"])
            sub = await self._environment.exec(plan["submit_cmd"], timeout_sec=10)
            if sub.return_code != 0:
                await self._reset()
                raise RuntimeError(f"persistent bash command submission failed: {sub.stderr or sub.stdout or 'no output'}")
            deadline, start_marker, end_marker = time.monotonic() + self._timeout_sec, plan["start_marker"], plan["end_marker"]
            while time.monotonic() < deadline:
                status = await self._status(end_marker)
                if status is not None:
                    rendered = await self._capture(start_marker, end_marker)
                    await self._environment.exec(plan["cleanup_cmd"], timeout_sec=10)
                    return rendered if status == 0 else (f"[exit code: {status}]" if not rendered else f"{rendered}\n[exit code: {status}]")
                if not await self._shell_alive():
                    rendered = await self._capture(start_marker, end_marker)
                    await self._reset()
                    return "\n".join(p for p in (rendered, "[shell exited]", SHELL_RESET_MESSAGE) if p)
                await asyncio.sleep(self._poll_interval_sec)
            rendered = await self._capture(start_marker, end_marker)
            await self._reset()
            return "\n".join(p for p in (rendered, f"[command timed out after {self._timeout_sec} seconds]", SHELL_RESET_MESSAGE) if p)

    async def close(self) -> None:
        async with self._lock:
            await self._reset()


class StrReplaceEditor:
    """Official Minimal editor semantics over Harbor file transfer methods."""

    def __init__(self, environment: BaseEnvironment) -> None:
        self._environment = environment

    @staticmethod
    def _path(value: Any) -> str:
        return str(_rust_call("rootless_vm_minimal_tools_text", {"action": "validate_path", "value": value}, sanitize=True))

    async def _kind(self, path: str) -> tuple[str, int | None, int | None]:
        res = await self._environment.exec(_rust_call("rootless_vm_minimal_editor_op", {"action": "kind_cmd", "path": path})["command"], timeout_sec=20)
        if res.return_code != 0:
            raise RuntimeError(res.stderr or res.stdout or "could not stat path")
        parsed = _rust_call("rootless_vm_minimal_editor_op", {"action": "parse_kind", "stdout": res.stdout or "absent"})
        return str(parsed["kind"]), parsed["size"], parsed["mode"]

    async def _read_file(self, path: str) -> tuple[str, int]:
        kind, size, mode = await self._kind(path)
        if kind == "absent":
            raise ValueError(f"The path {path} does not exist. Please provide a valid path.")
        if kind != "file" or size is None or mode is None:
            raise ValueError(f'cannot view "{path}": not a regular file')
        if size > MAX_EDIT_FILE_BYTES:
            raise ValueError(f"The file {path} exceeds the 32 MiB editor safety limit.")
        with tempfile.TemporaryDirectory(prefix="deepseek-minimal-editor-", dir=private_temporary_root()) as temp:
            local = Path(temp) / "file"
            await self._environment.download_file(path, local)
            try:
                return local.read_text(encoding="utf-8"), mode
            except UnicodeDecodeError as exc:
                raise ValueError(f"The file {path} is not valid UTF-8 text.") from exc

    async def _upload_temp(self, path: str, content: str, mode: int) -> str:
        target = PurePosixPath(path)
        remote_temp = str(target.parent / f".{target.name}.dsh-{secrets.token_hex(12)}.partial")
        with tempfile.TemporaryDirectory(prefix="deepseek-minimal-editor-", dir=private_temporary_root()) as temp:
            local = Path(temp) / "file"
            local.write_text(content, encoding="utf-8")
            local.chmod(mode)
            await self._environment.upload_file(local, remote_temp)
        return remote_temp

    async def _replace_file(self, path: str, content: str, mode: int) -> None:
        remote_temp = await self._upload_temp(path, content, mode)
        plan = _rust_call("rootless_vm_minimal_editor_op", {"action": "replace_cmd", "path": path, "remote_temp": remote_temp, "mode": mode})
        res = await self._environment.exec(plan["command"], timeout_sec=30)
        if res.return_code != 0:
            await self._environment.exec(plan["cleanup"], timeout_sec=10)
            raise RuntimeError(res.stderr or res.stdout or "file update failed")

    async def _view(self, path: str, view_range: Any) -> str:
        kind, _size, _mode = await self._kind(path)
        if kind == "absent":
            raise ValueError(f"The path {path} does not exist. Please provide a valid path.")
        if kind == "directory":
            if view_range is not None:
                raise ValueError("The `view_range` parameter is not allowed when `path` points to a directory.")
            res = await self._environment.exec(_rust_call("rootless_vm_minimal_editor_op", {"action": "dir_view_cmd", "path": path})["command"], timeout_sec=30)
            if res.return_code != 0:
                raise RuntimeError(res.stderr or res.stdout or "directory view failed")
            return str(_rust_call("rootless_vm_minimal_editor_op", {"action": "format_dir_view", "path": path, "stdout": res.stdout or ""})["output"])
        content, _mode = await self._read_file(path)
        return str(_rust_call("rootless_vm_minimal_editor_op", {"action": "view_file", "path": path, "content": content, "view_range": view_range}, sanitize=True)["output"])

    async def _create(self, path: str, file_text: Any) -> str:
        if not isinstance(file_text, str):
            raise ValueError("Parameter `file_text` is required for command: create")
        if (await self._kind(path))[0] != "absent":
            raise ValueError(f"File already exists at: {path}. Cannot overwrite files using command `create`.")
        remote_temp = await self._upload_temp(path, file_text, 0o644)
        plan = _rust_call("rootless_vm_minimal_editor_op", {"action": "create_cmd", "path": path, "remote_temp": remote_temp})
        res = await self._environment.exec(plan["command"], timeout_sec=30)
        if res.return_code != 0:
            await self._environment.exec(plan["cleanup"], timeout_sec=10)
            raise ValueError(f"File already exists at: {path}. Cannot overwrite files using command `create`.")
        return f"New file created successfully at: {path}"

    async def _edit_transform(self, action: str, path: str, **extra: Any) -> str:
        before, mode = await self._read_file(path)
        res = _rust_call("rootless_vm_minimal_editor_op", {"action": action, "path": path, "before": before, **extra}, sanitize=True)
        await self._replace_file(path, str(res["after"]), mode)
        return str(res["message"])

    async def run(self, arguments: dict[str, Any]) -> str:
        cmd, path = arguments.get("command"), self._path(arguments.get("path"))
        if cmd == "view":
            return await self._view(path, arguments.get("view_range"))
        if cmd == "create":
            return await self._create(path, arguments.get("file_text"))
        if cmd == "str_replace":
            return await self._edit_transform("str_replace", path, old_str=arguments.get("old_str"), new_str=arguments.get("new_str"))
        if cmd == "insert":
            return await self._edit_transform("insert", path, insert_line=arguments.get("insert_line"), new_str=arguments.get("new_str"))
        raise ValueError("Parameter `command` must be one of: view, create, str_replace, insert")


def tool_schema_digest() -> str:
    return _TOOL_SCHEMA_DIGEST
