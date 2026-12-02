"""Harbor adapter for Tofu's real production ``AgentRuntime`` kernel."""

from __future__ import annotations

import asyncio
import contextvars
import hashlib
import json
import math
import os
import time
from functools import partial
from pathlib import Path
from typing import Any

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from serverctl_pkg._rust_bridge import call as _rust_call

from evaluations.swebench.tofu_kimi_runtime import (
    TOFU_BENCHMARK_MODELS as _BENCHMARK_MODELS,
    TOFU_KIMI_HARBOR_SYSTEM_PROMPT as _SYSTEM_PROMPT,
    TOFU_KIMI_TOOL_SURFACES as _TOOL_SURFACES,
    tofu_kimi_clean_tool_schemas,
    tofu_kimi_custom_tools,
    tofu_kimi_production_custom_tools,
    tofu_kimi_production_tool_catalog,
    tofu_kimi_prompt_contract_sha256,
    tofu_kimi_search_enabled,
    tofu_kimi_tool_catalog_sha256,
    tofu_kimi_tool_schema_sha256,
)
from rootless_vm.trajectory import write_collected_trajectory
from tofu_agent import AgentRuntime, ModelRoutingConfig, __version__

_EVENT_OBSERVATION_SCHEMA = "tofu.harbor-runtime-event-observation/v1"
_HARBOR_EVIDENCE_SCHEMA = "tofu.harbor-production-kimi-evidence/v1"
_TOOL_AUDIT_SCHEMA = "tofu.harbor-custom-tool-audit/v1"
_CUSTOM_TOOLS = tofu_kimi_custom_tools()
_GUEST_WORKSPACE_DEFAULT = "/app"


async def _durable_io(function, /, *args, **kwargs):
    """Await one blocking operation without freezing Harbor's shared loop."""
    context = contextvars.copy_context()
    pending = asyncio.get_running_loop().run_in_executor(None, partial(context.run, function, *args, **kwargs))
    try:
        return await asyncio.shield(pending)
    except asyncio.CancelledError:
        while not pending.done():
            try:
                await asyncio.shield(pending)
            except asyncio.CancelledError:
                continue
        pending.result()
        raise


def _harbor_model_routing(*, base_url: str, api_key: str, thinking_format: str, model: str) -> ModelRoutingConfig:
    """Build the benchmark's single, explicit v2 access authority."""
    spec = _BENCHMARK_MODELS[str(model)]
    from lib.model_info._context import context_profile

    built = _rust_call(
        "rootless_vm_runtime_agent_model_routing",
        {"spec": spec, "official_context": int(context_profile(spec["model_id"])["window"]), "base_url": base_url, "thinking_format": thinking_format},
    )
    return ModelRoutingConfig(
        document=built["document"], model=built["model"], routing=built["routing"],
        credential_secrets={str(built["secret_reference"]): api_key},
    )


def _canonical_sha256(value: Any) -> str:
    return str(_rust_call("rootless_vm_runtime_agent_helpers", {"action": "canonical_sha256", "value": value})["sha256"])


def _atomic_private_json(path: Path, payload: dict[str, Any]) -> None:
    _rust_call("rootless_vm_runtime_agent_helpers", {"action": "atomic_private_json", "path": str(path), "payload": payload}, sanitize=True)


class _PrivateEventWriter:
    def __init__(self, path: Path) -> None:
        path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        path.parent.chmod(0o700)
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        self.path = path
        self._handle = os.fdopen(descriptor, "w", encoding="utf-8")
        self.write_count = 0
        self.write_total_ms = self.write_max_ms = 0.0

    def append(self, event: dict[str, Any], observed_at: int | None = None) -> int:
        observed_at = time.time_ns() if observed_at is None else observed_at
        row = {"contractVersion": _EVENT_OBSERVATION_SCHEMA, "observedAtUnixNs": observed_at, "event": event}
        self._handle.write(json.dumps(row, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n")
        self._handle.flush()
        os.fsync(self._handle.fileno())
        return observed_at

    async def append_async(self, event: dict[str, Any]) -> int:
        observed_at, started = time.time_ns(), time.monotonic()
        try:
            return await _durable_io(self.append, event, observed_at)
        finally:
            elapsed = (time.monotonic() - started) * 1000
            self.write_count += 1
            self.write_total_ms += elapsed
            self.write_max_ms = max(self.write_max_ms, elapsed)

    def metrics(self) -> dict[str, Any]:
        return {
            "contractVersion": "tofu.harbor-evidence-io/v1",
            "eventWriteCount": self.write_count,
            "eventWriteTotalMs": self.write_total_ms,
            "eventWriteMaxMs": self.write_max_ms,
            "measurement": "Serialized off-loop write and fsync, including executor queue wait.",
        }

    def close(self) -> None:
        if not self._handle.closed:
            self._handle.close()


def _bounded_timeout(value: Any, default: int) -> int:
    return int(_rust_call("rootless_vm_runtime_agent_helpers", {"action": "bounded_timeout", "value": value, "default": default}, sanitize=True)["timeout"])


def _bounded_output(stdout: str | None, stderr: str | None, return_code: int, *, suffix: str = "") -> tuple[str, dict[str, Any]]:
    res = _rust_call("rootless_vm_runtime_agent_helpers", {"action": "bounded_output", "stdout": stdout, "stderr": stderr, "return_code": int(return_code), "suffix": suffix})
    return str(res["content"]), dict(res["audit"])


def _literal_result(content: str) -> tuple[str, dict[str, Any]]:
    res = _rust_call("rootless_vm_runtime_agent_helpers", {"action": "literal_result", "content": content})
    return str(res["content"]), dict(res["audit"])


def _usage_int(usage: dict[str, Any], *keys: str) -> int:
    return int(_rust_call("rootless_vm_runtime_agent_helpers", {"action": "usage_int", "usage": usage, "keys": list(keys)}, sanitize=True)["value"])


def _clean_tool_schemas() -> list[dict[str, Any]]:
    return tofu_kimi_clean_tool_schemas()


def _guest_os_version(uname_sr: str | None) -> str:
    return str(_rust_call("rootless_vm_runtime_agent_helpers", {"action": "guest_os_version", "uname_sr": uname_sr})["version"])


def _guest_environment_message(*, project_path: str, is_git: bool, guest_os_version: str, guest_workspace: str) -> str:
    return str(_rust_call("rootless_vm_runtime_agent_helpers", {"action": "guest_environment_message", "project_path": project_path, "is_git": is_git, "guest_os_version": guest_os_version, "guest_workspace": guest_workspace})["message"])


def _guest_cwd(working_dir: Any, *, guest_rootfs: str) -> str | None:
    return _rust_call("rootless_vm_runtime_agent_helpers", {"action": "guest_cwd", "working_dir": str(working_dir) if working_dir is not None else None, "guest_rootfs": guest_rootfs})["cwd"]


def _guest_rootfs_of(environment: BaseEnvironment) -> str:
    return str(getattr(environment, "_guest_rootfs", None) or getattr(environment, "guest_rootfs", None) or "").strip()


def _atif(
    *, instruction: str, final_output: str, usage: dict[str, Any], tool_audit: list[dict[str, Any]],
    experiment_arm: str, runtime_config_sha256: str, prompt_contract_sha256: str, model: str,
    system_message: str | None = None, tool_schema_sha256: str | None = None,
    tool_surface: str = "exclusive", tool_definitions: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    return dict(
        _rust_call(
            "rootless_vm_runtime_agent_atif",
            {
                "instruction": instruction, "final_output": final_output, "usage": usage, "tool_audit": tool_audit,
                "experiment_arm": experiment_arm, "runtime_config_sha256": runtime_config_sha256,
                "prompt_contract_sha256": prompt_contract_sha256, "model": model, "version": __version__,
                "system_message": _SYSTEM_PROMPT if system_message is None else system_message,
                "tool_schema_sha256": tofu_kimi_tool_schema_sha256() if tool_schema_sha256 is None else tool_schema_sha256,
                "tool_surface": str(tool_surface),
                "tool_definitions": _clean_tool_schemas() if tool_definitions is None else tool_definitions,
            },
            sanitize=True,
        )
    )


class TofuKimiRuntimeAgent(BaseAgent):
    """Run a Harbor task through Tofu's normal production orchestrator."""

    SUPPORTS_ATIF = True

    def __init__(
        self, logs_dir: Path, model_name: str | None = None, *,
        upstream_base_url_env: str, upstream_api_key_env: str, provider_face: str, provider_slot_id: str,
        experiment_arm: str, runtime_config: dict[str, Any], runtime_config_sha256: str,
        model: str = "kimi-k3", reasoning_effort: str = "high", thinking_format: str = "",
        timeout_sec: int = 3600, command_timeout_sec: int = 480, tool_surface: str = "exclusive",
        guest_workspace: str = _GUEST_WORKSPACE_DEFAULT, **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        cloned_cfg = json.loads(json.dumps(runtime_config))
        cfg = _rust_call(
            "rootless_vm_runtime_agent_init_validate",
            {
                "model": str(model), "model_name": model_name, "allowed_models": list(_BENCHMARK_MODELS.keys()),
                "runtime_config": cloned_cfg, "runtime_config_sha256": str(runtime_config_sha256),
                "reasoning_effort": str(reasoning_effort), "timeout_sec": int(timeout_sec),
                "command_timeout_sec": int(command_timeout_sec), "tool_surface": str(tool_surface),
                "allowed_tool_surfaces": list(_TOOL_SURFACES), "guest_workspace": str(guest_workspace or ""),
            },
        )
        self._model, self._upstream_base_url_env, self._upstream_api_key_env = str(model), str(upstream_base_url_env), str(upstream_api_key_env)
        self._provider_face, self._provider_slot_id, self._experiment_arm = str(provider_face), str(provider_slot_id), str(experiment_arm)
        self._runtime_config, self._runtime_config_sha256 = cloned_cfg, str(cfg["runtime_config_sha256"])
        self._reasoning_effort, self._thinking_format = str(cfg["reasoning_effort"]), str(thinking_format or "")
        self._timeout_sec, self._command_timeout_sec = int(cfg["timeout_sec"]), int(cfg["command_timeout_sec"])
        self._tool_surface, self._guest_workspace = str(cfg["tool_surface"]), str(cfg["guest_workspace"])

    @staticmethod
    def name() -> str:
        return "tofu-kimi-runtime"

    def version(self) -> str:
        return __version__

    async def setup(self, environment: BaseEnvironment) -> None:
        del environment

    async def _execute_tool(
        self, event: dict[str, Any], environment: BaseEnvironment, state: dict[str, Any]
    ) -> tuple[str, bool, dict[str, Any]]:
        prep = _rust_call(
            "rootless_vm_runtime_agent_tool_prep",
            {"tool_surface": self._tool_surface, "command_timeout_sec": self._command_timeout_sec, "event": event, "state": state},
            sanitize=True,
        )
        if prep["action"] == "immediate":
            if prep.get("submitted_summary"):
                state["submittedSummary"] = str(prep["submitted_summary"])
            return str(prep["content"]), bool(prep["is_error"]), dict(prep["audit"])
        if prep["kind"] == "run":
            result = await environment.exec(**prep["exec_kwargs"])
            state["ranCommand"] = True
            state["lastSuccessfulCommand"] = str(prep["command"]) if int(result.return_code) == 0 else None
            content, audit = _bounded_output(result.stdout, result.stderr, result.return_code)
            return content, False, audit
        state["lastSuccessfulCommand"] = None
        result = await environment.exec(**prep["exec_kwargs"])
        suffix = "\nValidation passed. Return the final answer now." if int(result.return_code) == 0 else ""
        rendered, audit = _bounded_output(result.stdout, result.stderr, result.return_code, suffix=suffix)
        if int(result.return_code) == 0:
            state["lastSuccessfulCommand"], state["submittedSummary"] = str(prep["command"]), str(prep["summary"])
            return rendered, False, audit
        return rendered, True, audit

    def _compose_production_static_prompt(
        self, *, project_path: str, tool_catalog: list[dict[str, Any]],
        environment_disabled: bool, runtime_config: dict[str, Any],
    ) -> str:
        from lib.tasks_pkg import system_prompt_base

        requested_profile = "auto"
        try:
            from lib.context_experiment_flags import normalize_context_experiment_flags

            requested_profile = normalize_context_experiment_flags(runtime_config)["responses"]["promptProfile"]
        except Exception:
            pass
        profile = system_prompt_base.resolve_static_prompt_profile(self._model, requested_profile)
        tool_names = {str((t.get("function") or {}).get("name") or "") for t in tool_catalog} - {""}
        return system_prompt_base.build_static_prompt(
            cwd=project_path, is_git=os.path.isdir(os.path.join(project_path, ".git")),
            model=self._model, has_real_tools=True, is_code_context=True,
            tool_names=tool_names, tool_search_available=False,
            disabled_blocks={"environment"} if environment_disabled else None,
            include_date=False, include_environment=False, profile=profile,
        )

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        upstream = str(os.environ.get(self._upstream_base_url_env) or "").strip()
        api_key = str(os.environ.get(self._upstream_api_key_env) or "")
        if not upstream or not api_key:
            raise RuntimeError("Tofu Kimi host-only provider inputs are missing")
        model_routing = _harbor_model_routing(base_url=upstream, api_key=api_key, thinking_format=self._thinking_format, model=self._model)
        production = self._tool_surface == "production"
        project_path = guest_os_version = guest_rootfs = tool_catalog_sha256 = production_system_prompt = ""
        tool_catalog: list[dict[str, Any]] = []
        search_enabled = False
        if production:
            guest_rootfs = _guest_rootfs_of(environment)
            if not guest_rootfs:
                raise RuntimeError("production tool surface requires the rootless QEMU environment's host-visible guest rootfs")
            from rootless_vm.harbor_environment import _container_rootfs_path

            project_path = _container_rootfs_path(guest_rootfs, self._guest_workspace)
            try:
                probe = await environment.exec(command="uname -sr", timeout_sec=30)
                if int(probe.return_code) == 0:
                    guest_os_version = _guest_os_version(probe.stdout)
            except Exception:
                guest_os_version = ""
            search_enabled = tofu_kimi_search_enabled(self._runtime_config)
            tool_catalog = tofu_kimi_production_tool_catalog(search_enabled=search_enabled)
            tool_catalog_sha256 = tofu_kimi_tool_catalog_sha256(tool_catalog)
        prepared = _rust_call(
            "rootless_vm_runtime_agent_helpers",
            {
                "action": "prepare_run", "runtime_config": self._runtime_config,
                "reasoning_effort": self._reasoning_effort, "production": production,
                "instruction": instruction, "system_prompt": _SYSTEM_PROMPT,
                "project_path": project_path, "guest_workspace": self._guest_workspace,
                "guest_os_version": guest_os_version, "is_git": bool(project_path) and os.path.isdir(os.path.join(project_path, ".git")),
                "tool_catalog": tool_catalog,
            },
            sanitize=True,
        )
        runtime_config, environment_message, initial_messages = (
            dict(prepared["runtime_config"]), str(prepared["environment_message"]), list(prepared["initial_messages"])
        )
        if production:
            try:
                production_system_prompt = self._compose_production_static_prompt(
                    project_path=project_path, tool_catalog=tool_catalog,
                    environment_disabled=bool(environment_message), runtime_config=runtime_config,
                )
            except Exception:
                production_system_prompt = ""
        evidence_dir = self.logs_dir / "tofu-kimi-evidence"
        events_path, runtime_evidence_path, tool_audit_path = (
            evidence_dir / "events.jsonl", evidence_dir / "runtime-evidence.json", evidence_dir / "tool-audit.json"
        )
        writer = _PrivateEventWriter(events_path)
        started_at, first_event_at = time.time_ns(), 0
        tool_audit: list[dict[str, Any]] = []
        state: dict[str, Any] = {"ranCommand": False, "lastSuccessfulCommand": None, "submittedSummary": ""}
        if production:
            state["guestRootfs"] = guest_rootfs
        execution = result = runtime_evidence = None
        runtime = AgentRuntime.local(
            model_routing=model_routing, model_routing_source="harbor-formal-kimi",
            subject_id="benchmark:harbor-tofu-kimi", max_inflight=1,
        )
        custom_tools, custom_tools_mode = (tofu_kimi_production_custom_tools(), "augment") if production else (_CUSTOM_TOOLS, "exclusive")
        try:
            execution = runtime.start(
                initial_messages, config=runtime_config, custom_tools=custom_tools, custom_tools_mode=custom_tools_mode,
                request_id=str(self.context_id or self.session_id or f"harbor-{started_at}"), timeout_s=float(self._timeout_sec),
            )
            async for event in execution.events_async(timeout_s=float(self._timeout_sec)):
                observed_at = await writer.append_async(event)
                if event.get("type") == "done" and event.get("error"):
                    from evaluations.native_failure import native_failure_receipt

                    state["runtimeFailure"] = native_failure_receipt(event["error"])
                if not first_event_at:
                    first_event_at = observed_at
                if event.get("type") != "custom_tool_call":
                    continue
                call_id = str(event.get("callId") or "")
                if not call_id:
                    raise RuntimeError("custom tool event is missing callId")
                tool_started_at = time.time_ns()
                tool_result, is_error, result_audit = await self._execute_tool(event, environment, state)
                resolved_at = time.time_ns()
                resolution_accepted = execution.resolve_custom_tool_call(call_id, tool_result, is_error=is_error)
                tool_audit.append(
                    dict(
                        _rust_call(
                            "rootless_vm_runtime_agent_helpers",
                            {
                                "action": "tool_audit_row", "call_id": call_id, "tool_name": str(event.get("toolName") or ""),
                                "arguments": event.get("arguments") or {}, "result": tool_result, "is_error": bool(is_error),
                                "resolution_accepted": resolution_accepted, "observed_at": observed_at,
                                "tool_started_at": tool_started_at, "resolved_at": resolved_at, "result_audit": result_audit,
                            },
                            sanitize=True,
                        )
                    )
                )
                await _durable_io(_atomic_private_json, tool_audit_path, {"contractVersion": _TOOL_AUDIT_SCHEMA, "calls": tool_audit})
                if not resolution_accepted:
                    raise RuntimeError("production runtime rejected its owned custom tool result")
            result = await execution.result_async(timeout_s=1.0)
        finally:
            try:
                await _durable_io(writer.close)
            finally:
                try:
                    await _durable_io(runtime.close, abort=True)
                finally:
                    if execution is not None:
                        runtime_evidence = execution.evidence_snapshot()
                        await _durable_io(_atomic_private_json, runtime_evidence_path, runtime_evidence)
                        ev_usage = runtime_evidence.get("usage")
                        if isinstance(ev_usage, dict):
                            context.n_input_tokens = _usage_int(ev_usage, "prompt_tokens", "input_tokens")
                            context.n_output_tokens = _usage_int(ev_usage, "completion_tokens", "output_tokens")
                    if not tool_audit_path.exists():
                        await _durable_io(_atomic_private_json, tool_audit_path, {"contractVersion": _TOOL_AUDIT_SCHEMA, "calls": []})
                    await _durable_io(_atomic_private_json, evidence_dir / "io-metrics.json", writer.metrics())
        if execution is None or result is None or runtime_evidence is None:
            raise RuntimeError("production AgentRuntime did not return a result")
        completed_at = time.time_ns()
        usage = {**dict(result.usage), "apiRounds": list(runtime_evidence.get("apiRounds") or [])}
        prompt_contract_sha256 = tofu_kimi_prompt_contract_sha256(
            self._runtime_config, tool_surface=self._tool_surface, tool_catalog_sha256=tool_catalog_sha256 if production else "",
        )
        tool_schema_sha256 = tool_catalog_sha256 if production else tofu_kimi_tool_schema_sha256()
        await _durable_io(
            write_collected_trajectory, self.logs_dir / "trajectory.json",
            _atif(
                instruction=instruction, final_output=result.content, usage=usage, tool_audit=tool_audit,
                experiment_arm=self._experiment_arm, runtime_config_sha256=self._runtime_config_sha256,
                prompt_contract_sha256=prompt_contract_sha256, model=self._model,
                system_message=production_system_prompt if production else None,
                tool_schema_sha256=tool_schema_sha256, tool_surface=self._tool_surface,
                tool_definitions=[{"type": "function", "function": t["function"]} for t in tool_catalog] if production else None,
            ),
        )
        metadata = dict(
            _rust_call(
                "rootless_vm_runtime_agent_build_metadata",
                {
                    "runtime_evidence_path": str(runtime_evidence_path), "events_path": str(events_path),
                    "tool_audit_path": str(tool_audit_path), "production": production, "system_prompt": _SYSTEM_PROMPT,
                    "final_output": result.content, "started_at": started_at, "first_event_at": first_event_at,
                    "completed_at": completed_at, "model": self._model, "tofu_version": __version__,
                    "provider_face": self._provider_face, "provider_slot_id": self._provider_slot_id,
                    "experiment_arm": self._experiment_arm, "tool_surface": self._tool_surface,
                    "runtime_config_sha256": self._runtime_config_sha256, "prompt_contract_sha256": prompt_contract_sha256,
                    "tool_schema_sha256": tool_schema_sha256, "tool_calls": len(tool_audit),
                    "submitted": bool(state.get("submittedSummary")), "status": result.status,
                    "finish_reason": result.finish_reason, "project_path": project_path,
                    "guest_workspace": self._guest_workspace, "guest_os_version": guest_os_version,
                    "environment_message": environment_message, "tool_catalog_sha256": tool_catalog_sha256,
                    "production_system_prompt": production_system_prompt, "search_enabled": search_enabled,
                    "runtime_failure": state.get("runtimeFailure"),
                },
                sanitize=True,
            )
        )
        context.metadata = {"tofuKimiEvidence": metadata}
        if not result.ok:
            raise RuntimeError("production AgentRuntime did not reach a successful terminal state")
        if not math.isfinite(float(metadata["agentRunWallMs"])):
            raise RuntimeError("Tofu trial timing is invalid")


__all__ = ["TofuKimiRuntimeAgent"]
