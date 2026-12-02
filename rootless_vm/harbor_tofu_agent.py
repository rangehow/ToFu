"""Host-side Tofu agent for Harbor's rootless QEMU environment."""

from __future__ import annotations

import asyncio
import contextlib
import fcntl
import os
import stat
import threading
import time
from pathlib import Path
from typing import Any

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from lib.llm.llm_errors import PromptTooLongError
from serverctl_pkg._rust_bridge import call as _rust_call

from rootless_vm.host_paths import _host_path_context
from rootless_vm.trajectory import persist_host_atif

_CONSTANTS = _rust_call("rootless_vm_tofu_agent_constants")
_TOOLS: list[dict[str, Any]] = list(_CONSTANTS["tools"])
_TERMINAL_TOOL, _SUBMIT_TOOL = _TOOLS[0], _TOOLS[1]
_SYSTEM_PROMPT: str = str(_CONSTANTS["system_prompt"])
_TRUNCATION_NUDGE: str = str(_CONSTANTS["truncation_nudge"])
_EMPTY_ASSISTANT_PLACEHOLDER: str = str(_CONSTANTS["empty_assistant_placeholder"])


def _recovery_messages(instruction: str, transcript: list[dict[str, Any]], reason: str) -> list[dict[str, Any]]:
    return list(_rust_call("rootless_vm_tofu_agent_checkpoint_messages", {"mode": "recovery", "instruction": instruction, "transcript": transcript, "reason": reason}, sanitize=True)["messages"])


def _context_checkpoint_messages(instruction: str, transcript: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return list(_rust_call("rootless_vm_tofu_agent_checkpoint_messages", {"mode": "checkpoint", "instruction": instruction, "transcript": transcript}, sanitize=True)["messages"])


def _usage_prompt_tokens(usage: dict[str, Any]) -> int:
    return int(_rust_call("rootless_vm_tofu_agent_helpers", {"action": "usage_prompt_tokens", "usage": usage}, sanitize=True)["tokens"])


def _bounded_output(stdout: str | None, stderr: str | None, return_code: int) -> str:
    return str(_rust_call("rootless_vm_tofu_agent_helpers", {"action": "bounded_output", "stdout": stdout, "stderr": stderr, "return_code": int(return_code)})["text"])


def _bounded_timeout(requested: Any, default: int, multiplier: float = 1.0) -> int:
    return int(_rust_call("rootless_vm_tofu_agent_helpers", {"action": "bounded_timeout", "requested": requested, "default": default, "multiplier": float(multiplier)}, sanitize=True)["timeout"])


def _audit_usage(usage: dict[str, Any]) -> dict[str, Any]:
    return dict(_rust_call("rootless_vm_tofu_agent_helpers", {"action": "audit_usage", "usage": usage}, sanitize=True))


def _redact_audit_text(value: str) -> str:
    return str(_rust_call("rootless_vm_tofu_agent_helpers", {"action": "redact_audit_text", "value": value}))


def _redact_audit_value(value: Any) -> Any:
    return _rust_call("rootless_vm_tofu_agent_helpers", {"action": "redact_audit_value", "value": value}, sanitize=True)


def _persist_transcript(logs_dir: Path, transcript: list[dict[str, Any]], *, filename: str = "tofu-host-transcript.json") -> None:
    _rust_call("rootless_vm_tofu_agent_helpers", {"action": "persist_transcript", "logs_dir": str(logs_dir), "transcript": transcript, "filename": filename}, sanitize=True)


@contextlib.contextmanager
def _dispatch_slot(gate_dir: Path, limit: int):
    """Bound model calls across independent Harbor worker processes."""
    if not 1 <= limit <= 32:
        raise ValueError("global dispatch concurrency must be between 1 and 32")
    gate_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
    gate_stat = gate_dir.stat(follow_symlinks=False)
    if not stat.S_ISDIR(gate_stat.st_mode) or gate_stat.st_uid != os.getuid():
        raise PermissionError(f"unsafe dispatch gate directory: {gate_dir}")
    if gate_stat.st_mode & 0o077:
        raise PermissionError(f"dispatch gate directory is group/world accessible: {gate_dir}")
    directory_fd = os.open(gate_dir, os.O_RDONLY | os.O_DIRECTORY | getattr(os, "O_NOFOLLOW", 0))
    descriptors: list[int] = []
    acquired: int | None = None
    try:
        flags = os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | getattr(os, "O_NOFOLLOW", 0)
        for slot in range(limit):
            descriptors.append(os.open(f"slot-{slot:02d}.lock", flags, 0o600, dir_fd=directory_fd))
        offset = (os.getpid() + threading.get_ident()) % limit
        while acquired is None:
            for index in range(limit):
                descriptor = descriptors[(offset + index) % limit]
                try:
                    fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    continue
                acquired = descriptor
                break
            if acquired is None:
                time.sleep(0.05)
        yield
    finally:
        if acquired is not None:
            fcntl.flock(acquired, fcntl.LOCK_UN)
        for descriptor in descriptors:
            os.close(descriptor)
        os.close(directory_fd)


def _dispatch_model(
    messages: list[dict[str, Any]], model_name: str, max_tokens: int, timeout: float,
    max_retries: int, reasoning_effort: str, temperature: float, top_p: float,
    global_dispatch_concurrency: int, dispatch_gate_dir: Path, tools: list[dict[str, Any]],
    *, log_prefix: str,
) -> tuple[str, dict[str, Any]]:
    """Dispatch one physically pinned host-side model turn."""
    from lib.llm_dispatch import dispatch_chat, get_dispatcher

    dispatcher = get_dispatcher()
    dispatcher.initialize()
    plan = _rust_call(
        "rootless_vm_tofu_agent_dispatch_plan",
        {"phase": "prepare", "model_name": model_name, "physical_models": [s.model for s in dispatcher.slots], "top_p": top_p, "reasoning_effort": reasoning_effort},
    )
    gate_started = time.monotonic()
    with _dispatch_slot(dispatch_gate_dir, global_dispatch_concurrency):
        gate_wait_ms = round((time.monotonic() - gate_started) * 1000)
        result = dispatch_chat(
            messages, prefer_model=model_name, strict_model=True, exclude_models=set(plan["excluded_models"]),
            tools=tools, max_tokens=max_tokens, temperature=temperature, thinking_enabled=True,
            effort=reasoning_effort, extra=dict(plan["extra"]), timeout=timeout, max_retries=max_retries,
            log_prefix=log_prefix,
        )
    metadata = result[1].get("_dispatch")
    if isinstance(metadata, dict):
        metadata["gate_wait_ms"] = gate_wait_ms
    _rust_call("rootless_vm_tofu_agent_dispatch_plan", {"phase": "verify", "model_name": model_name, "served_model": metadata.get("model") if isinstance(metadata, dict) else None})
    return result


class TofuHostAgent(BaseAgent):
    """A small external-tool loop over Tofu's host-side model dispatcher."""

    def __init__(
        self, logs_dir: Path, model_name: str | None = None, max_rounds: int = 4096,
        max_output_tokens: int = 32768, dispatch_timeout_sec: float = 300.0, dispatch_max_retries: int = 8,
        global_dispatch_concurrency: int = 4, dispatch_gate_dir: str | os.PathLike[str] | None = None,
        context_checkpoint_tokens: int = 300_000, command_timeout_sec: int = 480,
        command_timeout_multiplier: float = 1.0, reasoning_effort: str = "max",
        temperature: float = 1.0, top_p: float = 0.95, **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        cfg = _rust_call(
            "rootless_vm_tofu_agent_init_validate",
            {
                **_host_path_context(), "model_name": model_name, "max_rounds": int(max_rounds),
                "max_output_tokens": int(max_output_tokens), "dispatch_timeout_sec": float(dispatch_timeout_sec),
                "dispatch_max_retries": int(dispatch_max_retries), "global_dispatch_concurrency": int(global_dispatch_concurrency),
                "dispatch_gate_dir": os.fspath(dispatch_gate_dir) if dispatch_gate_dir is not None else None,
                "context_checkpoint_tokens": int(context_checkpoint_tokens), "command_timeout_sec": int(command_timeout_sec),
                "command_timeout_multiplier": float(command_timeout_multiplier), "reasoning_effort": str(reasoning_effort),
                "temperature": float(temperature), "top_p": float(top_p),
            },
            sanitize=True,
        )
        self._max_rounds, self._max_output_tokens = int(cfg["max_rounds"]), int(cfg["max_output_tokens"])
        self._dispatch_timeout_sec, self._dispatch_max_retries = float(cfg["dispatch_timeout_sec"]), int(cfg["dispatch_max_retries"])
        self._global_dispatch_concurrency, self._dispatch_gate_dir = int(cfg["global_dispatch_concurrency"]), Path(cfg["dispatch_gate_dir"])
        self._context_checkpoint_tokens, self._command_timeout_sec = int(cfg["context_checkpoint_tokens"]), int(cfg["command_timeout_sec"])
        self._command_timeout_multiplier, self._reasoning_effort = float(cfg["command_timeout_multiplier"]), str(cfg["reasoning_effort"])
        self._temperature, self._top_p = float(cfg["temperature"]), float(cfg["top_p"])

    @staticmethod
    def name() -> str:
        return "tofu-host"

    def version(self) -> str:
        return "0.8.4"

    async def setup(self, environment: BaseEnvironment) -> None:
        return

    @staticmethod
    def _dispatch(
        messages: list[dict[str, Any]], model_name: str, max_tokens: int, timeout: float,
        max_retries: int, reasoning_effort: str, temperature: float, top_p: float,
        global_dispatch_concurrency: int, dispatch_gate_dir: Path,
    ) -> tuple[str, dict[str, Any]]:
        return _dispatch_model(
            messages, model_name, max_tokens, timeout, max_retries, reasoning_effort,
            temperature, top_p, global_dispatch_concurrency, dispatch_gate_dir,
            _TOOLS, log_prefix="[rootless-vm/harbor/tofu]",
        )

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        messages: list[dict[str, Any]] = [{"role": "system", "content": _SYSTEM_PROMPT}, {"role": "user", "content": instruction}]
        transcript: list[dict[str, Any]] = []
        input_tokens = output_tokens = provider_latency_ms = 0
        repeated_fingerprint: str | None = None
        repeated_result: str | None = None
        repeat_count = result_repeat_count = consecutive_lengths = 0
        recovery_count = context_checkpoint_count = length_retry_count = 0
        command_count = submit_count = validation_reuse_count = 0
        ran_command, last_successful_command, validation_summary = False, None, None
        started_at, exit_reason = time.monotonic(), "round_limit"
        dispatch_output_budget, dispatch_succeeded_since_checkpoint = self._max_output_tokens, True

        def checkpoint() -> None:
            _persist_transcript(self.logs_dir, transcript)
            persist_host_atif(
                self.logs_dir, transcript=transcript, instruction=instruction, system_prompt=_SYSTEM_PROMPT,
                agent_name=self.name(), agent_version=self.version(), model_name=self.model_name or "unknown",
                tool_definitions=_TOOLS, session_id=str(self.context_id or self.session_id or "") or None,
                credential_boundary="host-only", harness_profile="tofu",
            )

        for round_index in range(self._max_rounds):
            try:
                content, usage = await asyncio.to_thread(
                    self._dispatch, messages, self.model_name, dispatch_output_budget,
                    self._dispatch_timeout_sec, self._dispatch_max_retries, self._reasoning_effort,
                    self._temperature, self._top_p, self._global_dispatch_concurrency, self._dispatch_gate_dir,
                )
            except PromptTooLongError:
                if not dispatch_succeeded_since_checkpoint:
                    raise
                messages = _context_checkpoint_messages(instruction, transcript)
                context_checkpoint_count += 1
                dispatch_succeeded_since_checkpoint = False
                transcript.append({"round": round_index, "control": "fresh_context_checkpoint", "reason": "provider_prompt_too_long"})
                checkpoint()
                continue
            dispatch_succeeded_since_checkpoint = True
            turn = _rust_call("rootless_vm_tofu_agent_turn_step", {"phase": "after_dispatch", "round_index": round_index, "content": content or "", "usage": usage}, sanitize=True)
            tool_calls = turn["tool_calls"]
            provider_latency_ms += int(turn["latency_ms"])
            request_prompt_tokens = int(turn["request_prompt_tokens"])
            input_tokens += request_prompt_tokens
            output_tokens += int(turn["completion_tokens"])
            assistant = dict(turn["assistant"])
            transcript.append(turn["transcript_row"])
            checkpoint()
            messages.append(assistant)
            if not tool_calls:
                step = _rust_call(
                    "rootless_vm_tofu_agent_turn_step",
                    {
                        "phase": "no_tool_step", "round_index": round_index, "finish_reason": turn["finish_reason"],
                        "ran_command": ran_command, "request_prompt_tokens": request_prompt_tokens,
                        "context_checkpoint_tokens": self._context_checkpoint_tokens, "max_output_tokens": self._max_output_tokens,
                        "dispatch_output_budget": dispatch_output_budget, "consecutive_lengths": consecutive_lengths,
                        "recovery_count": recovery_count, "context_checkpoint_count": context_checkpoint_count,
                        "length_retry_count": length_retry_count, "truncated_tail": turn["truncated_tail"],
                        "completed_summary": turn["completed_summary"], "instruction": instruction, "transcript": transcript,
                    },
                    sanitize=True,
                )
                if step["outcome"] == "break":
                    exit_reason, validation_summary = str(step["exit_reason"]), str(step["validation_summary"])
                    break
                assistant["content"] = step["replace_last_content"]
                messages[-1] = assistant
                dispatch_succeeded_since_checkpoint = bool(step["dispatch_succeeded_since_checkpoint"])
                consecutive_lengths, dispatch_output_budget = int(step["consecutive_lengths"]), int(step["dispatch_output_budget"])
                recovery_count, context_checkpoint_count, length_retry_count = int(step["recovery_count"]), int(step["context_checkpoint_count"]), int(step["length_retry_count"])
                if step["outcome"] == "reset_messages":
                    messages = list(step["messages"])
                else:
                    messages.append(dict(step["nudge_message"]))
                transcript.append(step["transcript_append"])
                continue

            consecutive_lengths, dispatch_output_budget = 0, self._max_output_tokens
            fingerprint = turn["fingerprint"]
            repeat_count = repeat_count + 1 if fingerprint == repeated_fingerprint else 0
            repeated_fingerprint = fingerprint
            if repeat_count >= 3 and recovery_count >= 3:
                exit_reason = "no_progress"
                break

            recovery_reason: str | None = None
            for call_index, call in enumerate(tool_calls):
                effective_timeout_sec: int | None = None
                prep = _rust_call(
                    "rootless_vm_tofu_agent_turn_step",
                    {
                        "phase": "tool_call_prep", "round_index": round_index, "call_index": call_index, "call": call,
                        "ran_command": ran_command, "last_successful_command": last_successful_command,
                        "command_timeout_sec": self._command_timeout_sec, "command_timeout_multiplier": self._command_timeout_multiplier,
                    },
                    sanitize=True,
                )
                call_id, name = str(prep["call_id"]), str(prep["name"])
                submit_count += int(prep.get("submit_inc", 0))
                command_count += int(prep.get("command_inc", 0))
                validation_reuse_count += int(prep.get("reuse_inc", 0))
                if prep["action"] == "immediate":
                    result_text = str(prep["result_text"])
                    if prep.get("submitted"):
                        validation_summary, exit_reason = str(prep["validation_summary"]), "submitted"
                else:
                    effective_timeout_sec = int(prep["timeout_sec"])
                    if prep["kind"] == "submit":
                        last_successful_command = None
                        res = await environment.exec(command=prep["command"], timeout_sec=effective_timeout_sec)
                        result_text = _bounded_output(res.stdout, res.stderr, res.return_code)
                        if res.return_code == 0:
                            last_successful_command, validation_summary, exit_reason = str(prep["command"]), str(prep["summary"]), "submitted"
                    else:
                        res = await environment.exec(command=prep["command"], timeout_sec=effective_timeout_sec)
                        ran_command = True
                        last_successful_command = str(prep["command"]) if res.return_code == 0 else None
                        result_text = _bounded_output(res.stdout, res.stderr, res.return_code)
                messages.append({"role": "tool", "tool_call_id": call_id, "content": result_text})
                transcript.append({"round": round_index, "tool_call_id": call_id, "tool": name, "result": result_text, "effective_timeout_sec": effective_timeout_sec})
                checkpoint()
                if result_text == repeated_result:
                    result_repeat_count += 1
                else:
                    repeated_result, result_repeat_count = result_text, 1
                if result_repeat_count >= 3:
                    recovery_reason = "the same terminal result occurred three times"
                if exit_reason == "submitted":
                    break
            if exit_reason == "submitted":
                break
            post = _rust_call(
                "rootless_vm_tofu_agent_turn_step",
                {
                    "phase": "post_round_step", "round_index": round_index, "repeat_count": repeat_count,
                    "recovery_count": recovery_count, "context_checkpoint_count": context_checkpoint_count,
                    "request_prompt_tokens": request_prompt_tokens, "context_checkpoint_tokens": self._context_checkpoint_tokens,
                    "recovery_reason": recovery_reason, "instruction": instruction, "transcript": transcript,
                },
                sanitize=True,
            )
            if post["outcome"] == "break":
                exit_reason = str(post["exit_reason"])
                break
            if post["outcome"] in ("recovery", "checkpoint"):
                recovery_count, context_checkpoint_count = int(post["recovery_count"]), int(post["context_checkpoint_count"])
                messages = list(post["messages"])
                repeated_fingerprint = repeated_result = None
                repeat_count = result_repeat_count = 0
                if post["outcome"] == "recovery":
                    dispatch_output_budget = self._max_output_tokens
                else:
                    dispatch_succeeded_since_checkpoint = False
                transcript.append(post["transcript_append"])

        checkpoint()
        context.n_input_tokens, context.n_output_tokens = input_tokens, output_tokens
        context.metadata = dict(
            _rust_call(
                "rootless_vm_tofu_agent_turn_step",
                {
                    "phase": "final_metadata", "exit_reason": exit_reason,
                    "rounds": sum(1 for row in transcript if "assistant" in row),
                    "elapsed_sec": time.monotonic() - started_at, "model": self.model_name,
                    "validation_summary": validation_summary, "command_count": command_count,
                    "submit_count": submit_count, "validation_reuse_count": validation_reuse_count,
                    "recovery_count": recovery_count, "context_checkpoint_count": context_checkpoint_count,
                    "length_retry_count": length_retry_count, "provider_latency_ms": provider_latency_ms,
                    "max_output_tokens": self._max_output_tokens, "context_checkpoint_tokens": self._context_checkpoint_tokens,
                    "command_timeout_sec": self._command_timeout_sec, "command_timeout_multiplier": self._command_timeout_multiplier,
                    "reasoning_effort": self._reasoning_effort, "temperature": self._temperature, "top_p": self._top_p,
                },
                sanitize=True,
            )
        )
