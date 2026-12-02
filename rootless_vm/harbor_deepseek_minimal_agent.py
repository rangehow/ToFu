"""Host-side DeepSeek Harness Minimal adapter for rootless Harbor trials."""

from __future__ import annotations

import asyncio
import os
import time
from pathlib import Path
from typing import Any

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from serverctl_pkg._rust_bridge import call as _rust_call

from rootless_vm.deepseek_minimal_tools import MINIMAL_TOOLS, PersistentBash, StrReplaceEditor, tool_schema_digest
from rootless_vm.harbor_tofu_agent import _dispatch_model, _persist_transcript
from rootless_vm.host_paths import _host_path_context
from rootless_vm.trajectory import persist_host_atif

SYSTEM_PROMPT = "You are a helpful software engineer assistant."


class DeepSeekMinimalHostAgent(BaseAgent):
    """Official-Minimal-compatible tool loop over the host model dispatcher."""

    SUPPORTS_ATIF = True

    def __init__(
        self, logs_dir: Path, model_name: str | None = None, max_rounds: int = 4096,
        max_output_tokens: int = 256_000, context_window_tokens: int = 393_216,
        dispatch_timeout_sec: float = 300.0, dispatch_max_retries: int = 8,
        global_dispatch_concurrency: int = 4, dispatch_gate_dir: str | os.PathLike[str] | None = None,
        bash_timeout_sec: int = 300, reasoning_effort: str = "max",
        temperature: float = 1.0, top_p: float = 0.95, **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        cfg = _rust_call(
            "rootless_vm_deepseek_init_validate",
            {
                **_host_path_context(), "model_name": model_name, "max_rounds": int(max_rounds),
                "max_output_tokens": int(max_output_tokens), "context_window_tokens": int(context_window_tokens),
                "dispatch_timeout_sec": float(dispatch_timeout_sec), "dispatch_max_retries": int(dispatch_max_retries),
                "global_dispatch_concurrency": int(global_dispatch_concurrency),
                "dispatch_gate_dir": os.fspath(dispatch_gate_dir) if dispatch_gate_dir is not None else None,
                "bash_timeout_sec": int(bash_timeout_sec), "reasoning_effort": str(reasoning_effort),
                "temperature": float(temperature), "top_p": float(top_p),
            },
            sanitize=True,
        )
        self._max_rounds, self._max_output_tokens = int(cfg["max_rounds"]), int(cfg["max_output_tokens"])
        self._context_window_tokens, self._bash_timeout_sec = int(cfg["context_window_tokens"]), int(cfg["bash_timeout_sec"])
        self._dispatch_timeout_sec, self._dispatch_max_retries = float(cfg["dispatch_timeout_sec"]), int(cfg["dispatch_max_retries"])
        self._global_dispatch_concurrency, self._dispatch_gate_dir = int(cfg["global_dispatch_concurrency"]), Path(cfg["dispatch_gate_dir"])
        self._reasoning_effort, self._temperature, self._top_p = str(cfg["reasoning_effort"]), float(cfg["temperature"]), float(cfg["top_p"])

    @staticmethod
    def name() -> str:
        return "deepseek-minimal-host"

    def version(self) -> str:
        return "1.0.2"

    async def setup(self, environment: BaseEnvironment) -> None:
        return

    def _dispatch(self, messages: list[dict[str, Any]], max_output_tokens: int) -> tuple[str, dict[str, Any]]:
        assert self.model_name is not None
        return _dispatch_model(
            messages, self.model_name, max_output_tokens, self._dispatch_timeout_sec,
            self._dispatch_max_retries, self._reasoning_effort, self._temperature, self._top_p,
            self._global_dispatch_concurrency, self._dispatch_gate_dir, MINIMAL_TOOLS,
            log_prefix="[rootless-vm/harbor/deepseek-minimal]",
        )

    def _request_output_budget(self, messages: list[dict[str, Any]], observed_input_ratio: float = 1.0) -> tuple[int, int]:
        from lib.token_counter.heuristic import cheap_estimate

        res = _rust_call(
            "rootless_vm_deepseek_output_budget",
            {
                "estimated_input_tokens": int(cheap_estimate(messages, tools=MINIMAL_TOOLS)),
                "observed_input_ratio": float(observed_input_ratio),
                "context_window_tokens": self._context_window_tokens,
                "max_output_tokens": self._max_output_tokens,
            },
        )
        return int(res["budget"]), int(res["estimated_input_tokens"])

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        assert self.model_name is not None
        messages: list[dict[str, Any]] = [{"role": "system", "content": SYSTEM_PROMPT}, {"role": "user", "content": instruction}]
        transcript: list[dict[str, Any]] = []
        bash, editor = PersistentBash(environment, timeout_sec=self._bash_timeout_sec), StrReplaceEditor(environment)
        input_tokens = output_tokens = provider_latency_ms = tool_call_count = 0
        observed_input_ratio, started_at, exit_reason = 1.0, time.monotonic(), "round_limit"

        def checkpoint() -> None:
            _persist_transcript(self.logs_dir, transcript, filename="host-dispatch-transcript.json")
            persist_host_atif(
                self.logs_dir, transcript=transcript, instruction=instruction, system_prompt=SYSTEM_PROMPT,
                agent_name=self.name(), agent_version=self.version(), model_name=self.model_name or "unknown",
                tool_definitions=MINIMAL_TOOLS, session_id=str(self.context_id or self.session_id or "") or None,
                credential_boundary="host-only", harness_profile="deepseek-minimal",
            )

        try:
            for round_index in range(self._max_rounds):
                request_output_tokens, estimated_input_tokens = self._request_output_budget(messages, observed_input_ratio)
                content, usage = await asyncio.to_thread(self._dispatch, messages, request_output_tokens)
                turn = _rust_call(
                    "rootless_vm_deepseek_turn_process",
                    {
                        "phase": "after_dispatch", "round_index": round_index, "content": content or "", "usage": usage,
                        "context_window_tokens": self._context_window_tokens, "estimated_input_tokens": estimated_input_tokens,
                        "request_output_tokens": request_output_tokens, "observed_input_ratio": observed_input_ratio,
                    },
                    sanitize=True,
                )
                observed_input_ratio = float(turn["observed_input_ratio"])
                input_tokens += int(turn["prompt_tokens"])
                output_tokens += int(turn["completion_tokens"])
                provider_latency_ms += int(turn["latency_ms"])
                transcript.append(turn["transcript_row"])
                checkpoint()
                messages.append(dict(turn["assistant"]))
                if not turn["parsed_calls"]:
                    exit_reason = "completed"
                    break
                for call in turn["parsed_calls"]:
                    call_id, name = str(call["call_id"]), str(call["name"])
                    if "error" in call:
                        result_text = str(call["error"])
                    else:
                        try:
                            result_text = await bash.run(str(call["command"])) if name == "bash" else await editor.run(dict(call["arguments"]))
                        except Exception as exc:
                            result_text = f"Error: {exc}"
                    messages.append({"role": "tool", "tool_call_id": call_id, "content": result_text})
                    transcript.append({"round": round_index, "tool_call_id": call_id, "tool": name, "result": result_text, "effective_timeout_sec": self._bash_timeout_sec if name == "bash" else None})
                    tool_call_count += 1
                    checkpoint()
        finally:
            await bash.close()
            checkpoint()

        context.n_input_tokens, context.n_output_tokens = input_tokens, output_tokens
        context.metadata = dict(
            _rust_call(
                "rootless_vm_deepseek_turn_process",
                {
                    "phase": "final_metadata", "exit_reason": exit_reason,
                    "rounds": sum(1 for row in transcript if "assistant" in row),
                    "elapsed_sec": time.monotonic() - started_at, "model": self.model_name,
                    "tool_call_count": tool_call_count, "tool_schema_sha256": tool_schema_digest(),
                    "provider_latency_ms": provider_latency_ms, "max_output_tokens": self._max_output_tokens,
                    "context_window_tokens": self._context_window_tokens, "max_rounds": self._max_rounds,
                    "bash_timeout_sec": self._bash_timeout_sec, "reasoning_effort": self._reasoning_effort,
                    "temperature": self._temperature, "top_p": self._top_p,
                },
                sanitize=True,
            )
        )
