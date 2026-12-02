"""Pinned OpenCode guest runner over the host-only GLM benchmark proxy."""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import tarfile
import tempfile
import time
from pathlib import Path
from typing import Any

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from serverctl_pkg._rust_bridge import call as _rust_call

from evaluations.codex_kimi_proxy.codex_contract import benchmark_trial_token, write_trial_proxy_metrics
from evaluations.opencode_contract import (
    OPENCODE_PROVIDER_NPM_VERSION,
    OPENCODE_TRIAL_IDENTITY_FIELD,
    OPENCODE_VERSION,
    guest_config,
    guest_shell_command,
    verify_cache_seed,
    verify_opencode_binary,
)
from evaluations.opencode_proxy.projection import OpenCodeProjectionError, project_opencode_trial
from rootless_vm.harbor_codex_kimi_agent import _atomic_private_text, _private_directory
from rootless_vm.host_paths import private_temporary_root
from rootless_vm.trajectory import write_collected_trajectory

_GUEST_ROOT = "/var/tmp/tofu-opencode"
_EVIDENCE_SCHEMA = "tofu-opencode-guest-evidence/v1"


def _opencode_atif(*, instruction: str, projection: dict[str, Any], binary_sha256: str, trial_token: str, model: str) -> dict[str, Any]:
    return dict(
        _rust_call(
            "rootless_vm_opencode_atif",
            {
                "instruction": instruction, "projection": projection, "binary_sha256": binary_sha256,
                "trial_token": trial_token, "model": model, "opencode_version": OPENCODE_VERSION,
                "provider_npm_version": OPENCODE_PROVIDER_NPM_VERSION, "trial_identity_field": OPENCODE_TRIAL_IDENTITY_FIELD,
            },
            sanitize=True,
        )
    )


class OpenCodeGuestAgent(BaseAgent):
    """Execute the pinned OpenCode CLI inside one disposable QEMU task guest."""

    SUPPORTS_ATIF = True

    def __init__(
        self, logs_dir: Path, model_name: str | None = None, *,
        opencode_binary: str, opencode_sha256: str, opencode_cache_seed: str, model: str,
        proxy_trial_metrics_dir: str, proxy_service_name: str = "benchmark-proxy",
        context_tokens: int = 200_000, output_tokens: int = 131_072, timeout_sec: int = 3600,
        proxy_metrics_settle_timeout_sec: float = 60.0, **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        cfg = _rust_call(
            "rootless_vm_opencode_init_validate",
            {
                "model": str(model), "model_name": model_name, "opencode_sha256": str(opencode_sha256 or ""),
                "proxy_trial_metrics_dir": str(proxy_trial_metrics_dir), "proxy_service_name": str(proxy_service_name),
                "context_tokens": context_tokens if type(context_tokens) is int else None,
                "output_tokens": output_tokens if type(output_tokens) is int else None,
                "timeout_sec": int(timeout_sec), "proxy_metrics_settle_timeout_sec": float(proxy_metrics_settle_timeout_sec),
                "uid": os.getuid(), "home": str(Path.home()),
            },
            sanitize=True,
        )
        self._model, self._opencode_binary, self._opencode_sha256 = str(model), str(opencode_binary), str(cfg["opencode_sha256"])
        self._cache_seed, self._proxy_metrics_dir = str(opencode_cache_seed), Path(cfg["proxy_metrics_dir"])
        self._proxy_service_name = str(proxy_service_name)
        self._context_tokens, self._output_tokens, self._timeout_sec = int(cfg["context_tokens"]), int(cfg["output_tokens"]), int(cfg["timeout_sec"])
        self._proxy_metrics_settle_timeout_sec = float(cfg["proxy_metrics_settle_timeout_sec"])
        self._binary_info: dict[str, str] | None = None
        self._seed_info: dict[str, str] | None = None
        self._guest_proxy_url = ""
        self._setup_started_at_unix_ns = self._setup_completed_at_unix_ns = 0

    @staticmethod
    def name() -> str:
        return "opencode-guest"

    def version(self) -> str:
        return OPENCODE_VERSION

    async def setup(self, environment: BaseEnvironment) -> None:
        self._setup_started_at_unix_ns = time.time_ns()
        resolver = getattr(environment, "loopback_service_url", None)
        if not callable(resolver):
            raise TypeError("OpenCodeGuestAgent requires RootlessQemuEnvironment control-plane support")
        self._guest_proxy_url = str(resolver(self._proxy_service_name))
        self._binary_info = await asyncio.to_thread(verify_opencode_binary, self._opencode_binary, expected_sha256=self._opencode_sha256)
        self._seed_info = await asyncio.to_thread(verify_cache_seed, self._cache_seed)
        await environment.upload_file(self._binary_info["path"], f"{_GUEST_ROOT}/opencode")
        seed_archive = await asyncio.to_thread(self._stage_seed_archive)
        try:
            await environment.upload_file(seed_archive, f"{_GUEST_ROOT}/provider-cache.tar.gz")
        finally:
            Path(seed_archive).unlink(missing_ok=True)
        cmd = _rust_call("rootless_vm_opencode_guest_commands", {"phase": "setup_verify", "binary_sha256": self._binary_info["sha256"]})["command"]
        if int((await environment.exec(cmd, timeout_sec=180)).return_code) != 0:
            raise RuntimeError("uploaded OpenCode assets failed guest verification")
        self._setup_completed_at_unix_ns = time.time_ns()

    def _stage_seed_archive(self) -> str:
        assert self._seed_info is not None
        source = Path(self._seed_info["path"])
        descriptor, name = tempfile.mkstemp(prefix="opencode-provider-cache-", suffix=".tar.gz", dir=private_temporary_root(owner_root=self.logs_dir))
        try:
            with os.fdopen(descriptor, "wb") as handle:
                descriptor = -1
                with tarfile.open(fileobj=handle, mode="w:gz") as archive:
                    for child in ("package.json", "bun.lock", "node_modules"):
                        if (candidate := source / child).exists():
                            archive.add(candidate, arcname=child, filter=self._seed_tar_filter)
                handle.flush()
                os.fsync(handle.fileno())
        finally:
            if descriptor >= 0:
                os.close(descriptor)
        return name

    @staticmethod
    def _seed_tar_filter(info: tarfile.TarInfo) -> tarfile.TarInfo | None:
        if info.issym() or info.islnk() or info.isdev():
            return None
        info.uid = info.gid = 0
        info.uname = info.gname = ""
        return info

    async def _wait_for_trial_metrics(self, *, trial_token: str, target: Path) -> None:
        source = self._proxy_metrics_dir / f"{trial_token}.jsonl"
        deadline, last_size, stable = time.monotonic() + self._proxy_metrics_settle_timeout_sec, -1, 0
        while time.monotonic() < deadline:
            try:
                size = source.stat().st_size
            except FileNotFoundError:
                size = -1
            stable, last_size = (stable + 1 if (size > 0 and size == last_size) else 0), size
            if stable >= 3:
                await asyncio.to_thread(write_trial_proxy_metrics, str(source), str(target), trial_token=trial_token)
                return
            await asyncio.sleep(0.5)
        raise RuntimeError("tagged OpenCode proxy metrics did not settle")

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        if self._binary_info is None or self._seed_info is None or not self._guest_proxy_url:
            raise RuntimeError("OpenCodeGuestAgent.setup() did not complete")
        agent_run_started_at_unix_ns = time.time_ns()
        identity = str(self.context_id or self.session_id or self.logs_dir.resolve())
        trial_token = benchmark_trial_token(identity, hashlib.sha256(instruction.encode("utf-8")).hexdigest(), str(agent_run_started_at_unix_ns))
        evidence_dir = self.logs_dir / "opencode-evidence"
        evidence_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
        evidence_dir.chmod(0o700)
        prompt_host, config_host, raw_host, stderr_host, metrics_host = (
            evidence_dir / n for n in ("prompt.txt", "opencode.json", "opencode-events.jsonl", "opencode-stderr.log", "proxy-metrics.jsonl")
        )
        _atomic_private_text(prompt_host, instruction)
        _atomic_private_text(
            config_host,
            json.dumps(guest_config(proxy_url=self._guest_proxy_url, model=self._model, context_tokens=self._context_tokens, output_tokens=self._output_tokens, trial_token=trial_token), ensure_ascii=False, indent=2) + "\n",
        )
        guest_attempt = f"{_GUEST_ROOT}/{trial_token[:20]}"
        run_program = guest_shell_command(
            binary=f"{_GUEST_ROOT}/opencode", model=self._model, instruction_path=f"{guest_attempt}/prompt.txt",
            raw_output_path=f"{guest_attempt}/opencode-events.jsonl", stderr_path=f"{guest_attempt}/opencode-stderr.log",
        )
        plan = _rust_call("rootless_vm_opencode_guest_commands", {"phase": "run", "trial_token": trial_token, "run_program": run_program})
        await environment.upload_file(prompt_host, plan["guest_prompt"])
        await environment.upload_file(config_host, plan["guest_config"])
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
                projection = project_opencode_trial(raw_events=raw_host, proxy_metrics=metrics_host, trial_token=trial_token)
            except OpenCodeProjectionError as exc:
                projection_error = str(exc)
        finally:
            if not raw_host.exists():
                async def preserve_partial():
                    for guest, host in ((plan["guest_raw"], raw_host), (plan["guest_stderr"], stderr_host)):
                        try:
                            await environment.download_file(guest, host)
                            host.chmod(0o600)
                        except Exception:
                            pass

                try:
                    await asyncio.wait_for(preserve_partial(), timeout=30)
                except Exception:
                    pass
            try:
                await environment.exec(plan["cleanup_command"], timeout_sec=30)
            except Exception:
                pass
        exit_code = int(result.return_code) if result is not None else -1
        built = _rust_call(
            "rootless_vm_opencode_build_metadata",
            {
                "stderr_host": str(stderr_host), "agent_run_started_at_unix_ns": agent_run_started_at_unix_ns,
                "completed_at_unix_ns": time.time_ns(), "exit_code": exit_code, "trial_token": trial_token,
                "model": self._model, "opencode_version": OPENCODE_VERSION, "binary_sha256": self._binary_info["sha256"],
                "provider_npm_version": self._seed_info["version"], "proxy_service": self._proxy_service_name,
                "setup_started_ns": self._setup_started_at_unix_ns, "setup_completed_ns": self._setup_completed_at_unix_ns,
                "projection_error": projection_error, "projection": projection,
            },
            sanitize=True,
        )
        if projection is not None:
            context.n_input_tokens, context.n_output_tokens = int(built["n_input_tokens"]), int(built["n_output_tokens"])
            write_collected_trajectory(self.logs_dir / "trajectory.json", _opencode_atif(instruction=instruction, projection=projection, binary_sha256=self._binary_info["sha256"], trial_token=trial_token, model=self._model))
        context.metadata = {"opencodeEvidence": built["metadata"]}
        if projection is None:
            raise RuntimeError("OpenCode trial evidence could not be reconciled; retry as infrastructure")
        if exit_code != 0:
            raise RuntimeError("OpenCode CLI exited nonzero; the trial cannot be projected as complete")
        if not built["wall_ms_finite"]:
            raise RuntimeError("OpenCode trial timing is invalid")


__all__ = ["OpenCodeGuestAgent"]
