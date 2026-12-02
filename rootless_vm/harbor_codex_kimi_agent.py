"""Pinned Codex 0.149.1 guest runner over the host-only Kimi proxy."""

from __future__ import annotations

import asyncio
import hashlib
import os
import time
import uuid
from pathlib import Path
from typing import Any

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from serverctl_pkg._rust_bridge import call as _rust_call

from evaluations.codex_kimi_proxy.codex_contract import (
    CODEX_VERSION,
    benchmark_trial_token,
    build_codex_command,
    verify_codex_binary,
    write_trial_proxy_metrics,
)
from evaluations.long_agent_release.codex_projection import CodexProjectionError, project_codex_trial
from rootless_vm.trajectory import write_collected_trajectory

_GUEST_ROOT = "/var/tmp/tofu-codex-kimi"
_EVIDENCE_SCHEMA = "tofu-codex-kimi-guest-evidence/v1"


def _atomic_private_text(path: Path, value: str) -> None:
    _rust_call("rootless_vm_atomic_private_text", {"path": str(path), "value": value, "token": uuid.uuid4().hex[:12]})


def _private_directory(path: str | os.PathLike[str], label: str) -> Path:
    return Path(_rust_call("rootless_vm_private_directory", {"path": os.fspath(path), "label": label, "uid": os.getuid(), "home": str(Path.home())})["path"])


def _codex_atif(*, instruction: str, projection: dict[str, Any], binary_sha256: str, trial_token: str) -> dict[str, Any]:
    return dict(_rust_call("rootless_vm_codex_atif", {"instruction": instruction, "projection": projection, "binary_sha256": binary_sha256, "trial_token": trial_token, "codex_version": CODEX_VERSION}, sanitize=True))


class CodexKimiGuestAgent(BaseAgent):
    """Execute the pinned Codex CLI inside one disposable QEMU task guest."""

    SUPPORTS_ATIF = True

    def __init__(
        self, logs_dir: Path, model_name: str | None = None, *,
        codex_binary: str, codex_sha256: str, proxy_trial_metrics_dir: str,
        proxy_service_name: str = "benchmark-proxy", reasoning_effort: str = "high",
        timeout_sec: int = 3600, sandbox: str = "danger-full-access", **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        cfg = _rust_call(
            "rootless_vm_codex_init_validate",
            {
                "model_name": model_name, "codex_sha256": str(codex_sha256 or ""),
                "proxy_trial_metrics_dir": str(proxy_trial_metrics_dir), "proxy_service_name": str(proxy_service_name),
                "reasoning_effort": str(reasoning_effort), "timeout_sec": int(timeout_sec),
                "sandbox": str(sandbox), "uid": os.getuid(), "home": str(Path.home()),
            },
        )
        self._codex_binary, self._codex_sha256 = str(codex_binary), str(cfg["codex_sha256"])
        self._proxy_metrics_dir, self._proxy_service_name = Path(cfg["proxy_metrics_dir"]), str(proxy_service_name)
        self._reasoning_effort, self._timeout_sec, self._sandbox = str(cfg["reasoning_effort"]), int(cfg["timeout_sec"]), str(cfg["sandbox"])
        self._binary_info: dict[str, str] | None = None
        self._guest_proxy_url = ""
        self._setup_started_at_unix_ns = self._setup_completed_at_unix_ns = 0

    @staticmethod
    def name() -> str:
        return "codex-kimi-guest"

    def version(self) -> str:
        return CODEX_VERSION

    async def setup(self, environment: BaseEnvironment) -> None:
        self._setup_started_at_unix_ns = time.time_ns()
        resolver = getattr(environment, "loopback_service_url", None)
        if not callable(resolver):
            raise TypeError("CodexKimiGuestAgent requires RootlessQemuEnvironment control-plane support")
        self._guest_proxy_url = str(resolver(self._proxy_service_name))
        self._binary_info = await asyncio.to_thread(verify_codex_binary, self._codex_binary, expected_sha256=self._codex_sha256)
        await environment.upload_file(self._binary_info["path"], f"{_GUEST_ROOT}/codex")
        cmd = _rust_call("rootless_vm_codex_guest_commands", {"phase": "setup_verify", "binary_sha256": self._binary_info["sha256"]})["command"]
        if int((await environment.exec(cmd, timeout_sec=120)).return_code) != 0:
            raise RuntimeError("uploaded Codex binary failed guest SHA-256 verification")
        self._setup_completed_at_unix_ns = time.time_ns()

    async def _wait_for_trial_metrics(self, *, trial_token: str, target: Path) -> None:
        source = self._proxy_metrics_dir / f"{trial_token}.jsonl"
        deadline, last_size, stable = time.monotonic() + 5.0, -1, 0
        while time.monotonic() < deadline:
            try:
                size = source.stat().st_size
            except FileNotFoundError:
                size = -1
            stable, last_size = (stable + 1 if (size > 0 and size == last_size) else 0), size
            if stable >= 2:
                await asyncio.to_thread(write_trial_proxy_metrics, str(source), str(target), trial_token=trial_token)
                return
            await asyncio.sleep(0.1)
        raise RuntimeError("tagged Codex proxy metrics did not settle")

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        if self._binary_info is None or not self._guest_proxy_url:
            raise RuntimeError("CodexKimiGuestAgent.setup() did not complete")
        agent_run_started_at_unix_ns = time.time_ns()
        identity = str(self.context_id or self.session_id or self.logs_dir.resolve())
        trial_token = benchmark_trial_token(identity, hashlib.sha256(instruction.encode("utf-8")).hexdigest(), str(agent_run_started_at_unix_ns))
        evidence_dir = self.logs_dir / "codex-kimi-evidence"
        evidence_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
        evidence_dir.chmod(0o700)
        prompt_host, raw_host, stderr_host, metrics_host = (
            evidence_dir / n for n in ("prompt.txt", "codex-events.jsonl", "codex-stderr.log", "proxy-metrics.jsonl")
        )
        _atomic_private_text(prompt_host, instruction)
        command = build_codex_command(
            binary=f"{_GUEST_ROOT}/codex", proxy_base_url=self._guest_proxy_url,
            prompt="-", reasoning_effort=self._reasoning_effort, trial_token=trial_token, sandbox=self._sandbox,
        )
        plan = _rust_call("rootless_vm_codex_guest_commands", {"phase": "run", "trial_token": trial_token, "command": command})
        await environment.upload_file(prompt_host, plan["guest_prompt"])
        result = projection = None
        projection_error = ""
        try:
            result = await environment.exec(plan["shell_command"], env=plan["guest_env"], timeout_sec=self._timeout_sec)
            await environment.download_file(plan["guest_raw"], raw_host)
            raw_host.chmod(0o600)
            try:
                await environment.download_file(plan["guest_stderr"], stderr_host)
                stderr_host.chmod(0o600)
            except Exception:
                _atomic_private_text(stderr_host, "")
            await self._wait_for_trial_metrics(trial_token=trial_token, target=metrics_host)
            try:
                projection = project_codex_trial(raw_trajectory=raw_host, proxy_metrics=metrics_host)
            except CodexProjectionError as exc:
                projection_error = str(exc)
        finally:
            try:
                await environment.exec(plan["cleanup_command"], timeout_sec=30)
            except Exception:
                pass
        exit_code = int(result.return_code) if result is not None else -1
        built = _rust_call(
            "rootless_vm_codex_build_metadata",
            {
                "stderr_host": str(stderr_host), "agent_run_started_at_unix_ns": agent_run_started_at_unix_ns,
                "completed_at_unix_ns": time.time_ns(), "exit_code": exit_code, "trial_token": trial_token,
                "codex_version": CODEX_VERSION, "binary_sha256": self._binary_info["sha256"],
                "proxy_service": self._proxy_service_name, "setup_started_ns": self._setup_started_at_unix_ns,
                "setup_completed_ns": self._setup_completed_at_unix_ns, "projection_error": projection_error, "projection": projection,
            },
            sanitize=True,
        )
        if projection is not None:
            context.n_input_tokens, context.n_output_tokens = int(built["n_input_tokens"]), int(built["n_output_tokens"])
            write_collected_trajectory(self.logs_dir / "trajectory.json", _codex_atif(instruction=instruction, projection=projection, binary_sha256=self._binary_info["sha256"], trial_token=trial_token))
        context.metadata = {"codexKimiEvidence": built["metadata"]}
        if projection is None:
            raise RuntimeError("Codex trial evidence could not be reconciled; retry as infrastructure")
        if exit_code != 0:
            raise RuntimeError("Codex CLI exited nonzero; the trial cannot be projected as complete")
        if not built["wall_ms_finite"]:
            raise RuntimeError("Codex trial timing is invalid")


__all__ = ["CodexKimiGuestAgent"]
