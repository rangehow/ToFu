"""Harbor environment backed by a rootless QEMU guest."""

from __future__ import annotations

import asyncio
import json
import os
import tarfile
import tempfile
import uuid
from dataclasses import asdict
from pathlib import Path
from typing import TYPE_CHECKING, Any, Sequence

from harbor.environments.base import BaseEnvironment, ExecResult
from harbor.environments.capabilities import EnvironmentCapabilities
from harbor.models.task.config import NetworkMode as HarborNetworkMode, TaskOS
from harbor.models.trial.paths import EnvironmentPaths

if TYPE_CHECKING:
    from harbor.environments.base import EnvironmentPath

from serverctl_pkg._rust_bridge import call as _rust_call

from .dockerfile import dockerfile_base_image as _dockerfile_base_image
from .host_paths import private_temporary_root, validate_host_path
from .image_cache import PreparedImageCache, PreparedImageResult, PreparedImageSpec
from .image_store import resolve_image_store_entry
from .qemu import QemuRuntime
from .session import LoopbackServiceForward, NetworkMode, SandboxSession, SandboxSpec, qmp_start_timeout_sec

_CONTAINER = "task-env"
_DEFAULT_TRANSFER_LIMIT = 512 * 1024 * 1024
_VERIFIER_DIR_COMMANDS = ("chown 0:0 /logs/verifier", "chmod 0700 /logs/verifier")


def _checked_file(value: str | os.PathLike[str], label: str) -> Path:
    return Path(_rust_call("rootless_vm_harbor_env_verify_sha256", {"path": os.fspath(value), "label": label, "home": str(Path.home()), "check_file": True})["path"])


def _loopback_service_forwards(value: Any) -> tuple[LoopbackServiceForward, ...]:
    raw = [asdict(i) if isinstance(i, LoopbackServiceForward) else i for i in value] if isinstance(value, (list, tuple)) else value
    rows = _rust_call("rootless_vm_harbor_env_parse_forwards", {"value": raw}, sanitize=True)["forwards"]
    return tuple(LoopbackServiceForward(**row) for row in rows)


def _verify_sha256(path: Path, expected: str | None, label: str) -> None:
    if expected is not None:
        _rust_call("rootless_vm_harbor_env_verify_sha256", {"path": str(path), "expected": expected, "label": label, "check_file": False})


def _decode(data: bytes, truncated: bool) -> str:
    value = data.decode("utf-8", errors="replace")
    return value + "\n[rootless-vm: guest-agent output truncated]\n" if truncated else value


def _merged_environment(image_env: tuple[str, ...], overlay: dict[str, str]) -> list[str]:
    return list(_rust_call("rootless_vm_harbor_env_merged_environment", {"image_env": list(image_env), "overlay": overlay})["env"])


def _container_rootfs_path(rootfs: str, container_path: str) -> str:
    return str(_rust_call("rootless_vm_harbor_env_container_rootfs_path", {"rootfs": rootfs, "container_path": container_path})["path"])


def _container_timed_command(command: str, timeout: float) -> str:
    return str(_rust_call("rootless_vm_harbor_env_timed_command", {"command": command, "timeout": float(timeout)})["command"])


def _verifier_exec_timeout(default_timeout: float, task_timeout: float, multiplier: float) -> float:
    return float(_rust_call("rootless_vm_harbor_env_verifier_timeout", {"default_timeout": float(default_timeout), "task_timeout": float(task_timeout), "multiplier": float(multiplier)})["timeout"])


def _guest_network_setup_command(restricted_network: bool) -> str:
    return str(_rust_call("rootless_vm_harbor_env_guest_network_setup", {"restricted_network": bool(restricted_network)})["command"])


def _oci_config(
    *, rootfs: str, env: list[str], cwd: str, cpus: int | None, memory_mb: int | None, private_network_namespace: bool
) -> dict[str, object]:
    return dict(_rust_call("rootless_vm_harbor_env_oci_config", {"rootfs": rootfs, "env": env, "cwd": cwd, "cpus": cpus, "memory_mb": memory_mb, "private_network_namespace": private_network_namespace}))


class RootlessQemuEnvironment(BaseEnvironment):
    """Run Harbor's task container inside a disposable QEMU/TCG VM."""

    def __init__(
        self, *args: Any, base_disk: str | os.PathLike[str], image_iso: str | os.PathLike[str] | None = None,
        image_store: str | os.PathLike[str] | None = None, image_reference: str | None = None,
        python_runtime_image: str | None = None, qemu_path: str | os.PathLike[str] | None = None,
        qemu_img_path: str | os.PathLike[str] | None = None, state_root: str | os.PathLike[str] | None = None,
        prepared_cache_root: str | os.PathLike[str] | None = None, base_disk_sha256: str | None = None,
        image_iso_sha256: str | None = None, boot_timeout_sec: float = 360.0, image_prepare_timeout_sec: float = 3600.0,
        vm_cpus: int = 2, vm_memory_mib: int | None = None, transfer_limit_bytes: int = _DEFAULT_TRANSFER_LIMIT,
        egress_max_bytes: int = 4 * 1024**3, egress_global_concurrency: int = 16,
        loopback_service_forwards: Any = None, default_exec_timeout_sec: float = 900.0,
        verifier_timeout_multiplier: float = 1.0, virtual_time_shift: int | None = None, **kwargs: Any,
    ) -> None:
        raw_forwards = [asdict(i) if isinstance(i, LoopbackServiceForward) else i for i in loopback_service_forwards] if isinstance(loopback_service_forwards, (list, tuple)) else loopback_service_forwards
        init = _rust_call(
            "rootless_vm_harbor_env_init_validate",
            {
                "home": str(Path.home()), "base_disk": os.fspath(base_disk), "base_disk_sha256": base_disk_sha256,
                "image_iso": os.fspath(image_iso) if image_iso is not None else None,
                "image_store": os.fspath(image_store) if image_store is not None else None,
                "vm_cpus": int(vm_cpus), "vm_memory_mib": int(vm_memory_mib) if vm_memory_mib is not None else None,
                "transfer_limit_bytes": int(transfer_limit_bytes), "egress_max_bytes": int(egress_max_bytes),
                "egress_global_concurrency": int(egress_global_concurrency), "loopback_service_forwards": raw_forwards,
                "default_exec_timeout_sec": float(default_exec_timeout_sec),
                "verifier_timeout_multiplier": float(verifier_timeout_multiplier),
                "virtual_time_shift": int(virtual_time_shift) if virtual_time_shift is not None else None,
            },
            sanitize=True,
        )
        self._base_disk = Path(init["base_disk"])
        self._image_store_value = Path(image_store).expanduser() if image_store is not None else None
        self._build_context: Path | None = None
        self._runtime = QemuRuntime.discover(qemu=qemu_path, qemu_img=qemu_img_path)
        if self._runtime.qemu_img is None:
            raise RuntimeError("qemu-img is required for disposable VM overlays")
        self._state_root = (Path(state_root) if state_root else Path.cwd() / ".rootless-vm-state").expanduser()
        self._prepared_cache_root = Path(prepared_cache_root).expanduser() if prepared_cache_root is not None else None
        self._base_disk_sha256, self._image_reference_override, self._python_runtime_image = base_disk_sha256, image_reference, python_runtime_image
        self._boot_timeout_sec, self._image_prepare_timeout_sec = float(boot_timeout_sec), float(image_prepare_timeout_sec)
        self._vm_cpus, self._vm_memory_mib = int(vm_cpus), (int(vm_memory_mib) if vm_memory_mib is not None else None)
        self._transfer_limit_bytes, self._egress_max_bytes = int(transfer_limit_bytes), int(egress_max_bytes)
        self._egress_global_concurrency = int(egress_global_concurrency)
        self._loopback_services = tuple(LoopbackServiceForward(**row) for row in init["loopback_services"])
        self._default_exec_timeout_sec, self._verifier_timeout_multiplier = float(default_exec_timeout_sec), float(verifier_timeout_multiplier)
        self._task_verifier_timeout_sec: float | None = None
        self._virtual_time_shift = int(virtual_time_shift) if virtual_time_shift is not None else None
        self._session: SandboxSession | None = None
        self._prepared_result: PreparedImageResult | None = None
        self._container_backend, self._guest_rootfs, self._runc_user_cache = "docker", None, {"root": "0:0"}
        super().__init__(*args, **kwargs)
        if image_store is not None:
            if image_iso_sha256 is not None or image_reference is not None:
                raise ValueError("image_store supplies per-task image references and SHA-256 values")
            task_reference = self.task_env_config.docker_image
            if not task_reference:
                task_reference, self._build_context = _dockerfile_base_image(self.environment_dir), self.environment_dir
            self._image_iso, self._image_iso_sha256, self._image_reference_override, image_metadata = resolve_image_store_entry(image_store, task_reference)
            if isinstance(image_metadata.get("verifier_timeout_sec"), (int, float)):
                self._task_verifier_timeout_sec = float(image_metadata["verifier_timeout_sec"])
        else:
            assert image_iso is not None
            self._image_iso = _checked_file(image_iso, "image_iso")
            _verify_sha256(self._image_iso, image_iso_sha256, "image_iso")
            self._image_iso_sha256 = image_iso_sha256

    @staticmethod
    def type() -> str:
        return "rootless-qemu"

    @property
    def capabilities(self) -> EnvironmentCapabilities:
        return EnvironmentCapabilities(disable_internet=True, mounted=False)

    def loopback_service_url(self, name: str) -> str:
        for service in self._loopback_services:
            if service.name == name:
                return f"http://{service.guest_host}:{service.guest_port}"
        raise KeyError(f"loopback service is not configured: {name}")

    @classmethod
    def preflight(cls) -> None:
        if os.environ.get("ROOTLESS_VM_QEMU"):
            QemuRuntime.discover().preflight()

    def _validate_definition(self) -> None:
        mode = self.network_policy.network_mode
        mode_str = "no-network" if mode == HarborNetworkMode.NO_NETWORK else ("public" if mode == HarborNetworkMode.PUBLIC else str(mode))
        _rust_call(
            "rootless_vm_harbor_env_validate_definition",
            {
                "is_linux": self.task_env_config.os == TaskOS.LINUX, "has_docker_image": bool(self.task_env_config.docker_image),
                "has_image_store": self._image_store_value is not None, "has_prepared_cache_root": self._prepared_cache_root is not None,
                "environment_dir": str(self.environment_dir), "has_extra_compose": bool(self.extra_docker_compose_paths),
                "network_mode": mode_str, "startup_env_names": list(self._startup_env().keys()),
            },
        )

    @property
    def _guest(self):
        if self._session is None:
            raise RuntimeError("rootless-qemu environment is not started")
        return self._session.guest_agent

    async def _outer_exec(self, command: str, timeout: float = 120.0):
        return await asyncio.to_thread(self._guest.execute, command, timeout=timeout)

    async def _checked_outer(self, command: str, err_prefix: str = "", timeout: float = 120.0) -> None:
        res = await self._outer_exec(command, timeout=timeout)
        if res.return_code != 0:
            raise RuntimeError(f"{err_prefix}{_decode(res.stderr or res.stdout, False).strip()}")

    def _command_network_environment(self, *, is_verifier: bool) -> dict[str, str]:
        session = self._session
        if session is None or session.egress_proxy is None:
            return {}
        return dict(
            _rust_call(
                "rootless_vm_harbor_env_network_env",
                {"proxy_url": session.egress_proxy.proxy_url, "declared_hosts": [s.guest_host for s in getattr(self, "_loopback_services", ())], "is_verifier": bool(is_verifier)},
            )["env"]
        )

    def _network_environment(self) -> dict[str, str]:
        return self._command_network_environment(is_verifier=False)

    def _runtime_environment(self) -> dict[str, str]:
        return {**dict(self._startup_env()), **self._network_environment()}

    async def start(self, force_build: bool) -> None:
        if force_build:
            raise ValueError("rootless-qemu consumes a pre-fetched image and cannot build")
        if self._session is not None:
            raise RuntimeError("rootless-qemu environment is already started")
        image_reference = self._image_reference_override or self.task_env_config.docker_image
        assert image_reference
        res = _rust_call(
            "rootless_vm_harbor_env_start_plan",
            {
                "kind": "resources", "vm_memory_mib": self._vm_memory_mib,
                "effective_memory_mb": int(self._effective_memory_mb or 2048), "vm_cpus": self._vm_cpus,
                "effective_cpus": int(self._effective_cpus or 1), "effective_storage_mb": int(self._effective_storage_mb or 10 * 1024),
            },
        )
        memory_mib, cpus, disk_gib = int(res["memory_mib"]), int(res["cpus"]), int(res["disk_gib"])
        public_network = self.network_policy.network_mode == HarborNetworkMode.PUBLIC
        restricted_network = public_network or bool(self._loopback_services)
        base_disk, read_only_images, needs_payload_setup = self._base_disk, (self._image_iso,), True
        if self._prepared_cache_root is not None:
            prepared_spec = PreparedImageSpec(
                runtime=self._runtime, cache_root=self._prepared_cache_root, base_disk=self._base_disk,
                payload_iso=self._image_iso, task_image=image_reference, python_runtime_image=self._python_runtime_image,
                build_context=self._build_context, expected_base_disk_sha256=self._base_disk_sha256,
                expected_payload_iso_sha256=self._image_iso_sha256, memory_mib=memory_mib, cpus=cpus,
                boot_timeout_sec=self._boot_timeout_sec, prepare_timeout_sec=self._image_prepare_timeout_sec,
            )
            prepared = await asyncio.to_thread(lambda: PreparedImageCache(prepared_spec).prepare())
            self._prepared_result = prepared
            base_disk, image_reference, read_only_images, needs_payload_setup = prepared.disk, prepared.image_reference, (), False
            self._container_backend, self._guest_rootfs = prepared.runtime_backend, prepared.guest_rootfs
            self.logger.info("Prepared image cache %s recipe=%s elapsed=%.3fs", "hit" if prepared.cache_hit else "built", prepared.recipe_digest, prepared.elapsed_sec)
        session = SandboxSession(
            SandboxSpec(
                runtime=self._runtime, state_root=self._state_root, base_disk=base_disk, memory_mib=memory_mib,
                cpus=cpus, disk_virtual_size_gib=disk_gib, read_only_images=read_only_images,
                network=NetworkMode.PUBLIC if public_network else NetworkMode.NONE,
                loopback_services=self._loopback_services, egress_max_bytes=self._egress_max_bytes,
                egress_global_concurrency=self._egress_global_concurrency,
                virtual_time_shift=self._virtual_time_shift, disk_prepare_timeout_sec=self._boot_timeout_sec,
            )
        )
        self._session = session
        try:
            await asyncio.to_thread(session.start, timeout=qmp_start_timeout_sec())
            await asyncio.to_thread(session.wait_guest_agent, timeout=self._boot_timeout_sec)
            await self._checked_outer(_guest_network_setup_command(restricted_network), "failed to configure isolated guest networking: ", timeout=30.0)
            if public_network and (session.egress_proxy is None or not session.egress_proxy.is_alive()):
                raise RuntimeError("restricted host egress proxy exited during startup")
            if any(not relay.is_alive() for _service, relay in session.loopback_service_relays):
                raise RuntimeError("restricted host loopback service relay exited during startup")
            if needs_payload_setup:
                await self._checked_outer(_rust_call("rootless_vm_harbor_env_start_plan", {"kind": "payload_setup"})["command"], "failed to load task image in guest: ", timeout=420.0)
            if self._container_backend == "runc":
                assert self._prepared_result is not None and self._guest_rootfs is not None
                config = _oci_config(
                    rootfs=self._guest_rootfs, env=_merged_environment(self._prepared_result.image_env, self._runtime_environment()),
                    cwd=self.task_env_config.workdir or self._prepared_result.image_workdir or "/",
                    cpus=self.task_env_config.cpus, memory_mb=self.task_env_config.memory_mb, private_network_namespace=False,
                )
                guest_config = f"/var/tmp/rootless-config-{uuid.uuid4().hex}.json"
                with tempfile.TemporaryDirectory(prefix="rootless-oci-config-", dir=private_temporary_root(owner_root=self._state_root)) as temp:
                    host_config = Path(temp) / "config.json"
                    host_config.write_text(json.dumps(config, separators=(",", ":")), encoding="utf-8")
                    await asyncio.to_thread(self._guest.upload, host_config, guest_config)
                start_cmd = _rust_call("rootless_vm_harbor_env_start_plan", {"kind": "runc_start", "guest_config": guest_config})["command"]
            else:
                start_cmd = _rust_call(
                    "rootless_vm_harbor_env_start_plan",
                    {
                        "kind": "docker_start", "restricted_network": restricted_network, "image_reference": image_reference,
                        "cpus": self.task_env_config.cpus, "memory_mb": self.task_env_config.memory_mb,
                        "runtime_env": self._runtime_environment(), "workdir": self.task_env_config.workdir,
                    },
                )["command"]
            await self._checked_outer(start_cmd, "failed to start task container: ", timeout=120.0)
            if self._python_runtime_image and needs_payload_setup:
                seed_cmd = _rust_call("rootless_vm_harbor_env_start_plan", {"kind": "python_seed", "python_runtime_image": self._python_runtime_image})["command"]
                seed = await self._outer_exec(seed_cmd, timeout=300.0)
                if seed.return_code != 0:
                    await self._outer_exec("docker rm -f verifier-python >/dev/null 2>&1 || true; rm -rf /var/tmp/verifier-python-runtime", timeout=30.0)
                    raise RuntimeError("failed to seed offline Python runtime: " + _decode(seed.stderr or seed.stdout, False).strip())
            ensured = await self.ensure_dirs(self._mount_targets(writable_only=True), chmod=True)
            if ensured is not None and ensured.return_code != 0:
                raise RuntimeError("failed to create Harbor runtime directories: " + (ensured.stderr or ensured.stdout or "unknown error").strip())
            await self._upload_environment_dir_after_start()
        except Exception:
            await self.stop(delete=True)
            raise

    async def stop(self, delete: bool):
        session, self._session = self._session, None
        if session is not None:
            await asyncio.to_thread(session.delete if delete else session.stop)

    async def _grant_verifier_dir(self, verifier_user: str | int | None) -> None:
        if verifier_user is None:
            return
        runc_user = await self._runc_user_spec(verifier_user)
        cmd = _rust_call("rootless_vm_harbor_env_start_plan", {"kind": "grant_verifier_dir", "owner": runc_user or str(verifier_user), "backend": self._container_backend})["command"]
        await self._checked_outer(cmd, "failed to grant the verifier user its log directory: ", timeout=60.0)

    def _seal_verifier_dir(self, command: str, dirs: Sequence[EnvironmentPath]) -> str:
        if self.os == TaskOS.WINDOWS:
            return command
        return " && ".join([command, *_VERIFIER_DIR_COMMANDS]) if str(EnvironmentPaths.for_os(self.os).verifier_dir) in [str(p) for p in dirs] else command

    def _ensure_dirs_command(self, dirs: Sequence[EnvironmentPath], *, chmod: bool = True) -> str:
        return self._seal_verifier_dir(super()._ensure_dirs_command(dirs, chmod=chmod), dirs)

    def _empty_dirs_command(self, dirs: Sequence[EnvironmentPath], *, chmod: bool = True) -> str:
        return self._seal_verifier_dir(super()._empty_dirs_command(dirs, chmod=chmod), dirs)

    def _reset_dirs_command(self, *, remove_dirs: Sequence[EnvironmentPath], create_dirs: Sequence[EnvironmentPath], chmod_dirs: Sequence[EnvironmentPath] | None = None) -> str:
        return self._seal_verifier_dir(super()._reset_dirs_command(remove_dirs=remove_dirs, create_dirs=create_dirs, chmod_dirs=chmod_dirs), create_dirs)

    async def _runc_user_spec(self, user: str | int | None) -> str | None:
        if user is None:
            return None
        rendered = str(user)
        if rendered in self._runc_user_cache:
            return self._runc_user_cache[rendered]
        plan = _rust_call("rootless_vm_harbor_env_runc_user_parse", {"stage": "split", "rendered": rendered, "guest_rootfs": self._guest_rootfs or ""})
        if plan["user_is_dec"]:
            uid = primary_gid = plan["user_name"]
        else:
            lookup = await self._outer_exec(plan["passwd_cmd"], timeout=30.0)
            resolved = _rust_call("rootless_vm_harbor_env_runc_user_parse", {"stage": "resolve_passwd", "user_name": plan["user_name"], "returncode": lookup.return_code, "stdout": lookup.stdout.decode(errors="replace")})
            uid, primary_gid = resolved["uid"], resolved["primary_gid"]
        gid = primary_gid
        if plan["has_sep"]:
            if plan["group_name"] == "root":
                gid = "0"
            elif plan["group_cmd"] is None:
                gid = plan["group_name"]
            else:
                lookup = await self._outer_exec(plan["group_cmd"], timeout=30.0)
                gid = _rust_call("rootless_vm_harbor_env_runc_user_parse", {"stage": "resolve_group", "group_name": plan["group_name"], "returncode": lookup.return_code, "stdout": lookup.stdout.decode(errors="replace")})["gid"]
        self._runc_user_cache[rendered] = f"{uid}:{gid}"
        return self._runc_user_cache[rendered]

    async def exec(
        self, command: str, cwd: str | None = None, env: dict[str, str] | None = None,
        timeout_sec: int | None = None, user: str | int | None = None,
    ) -> ExecResult:
        is_verifier = "/tests/" in command and "/logs/verifier/" in command
        if is_verifier and self.os != TaskOS.WINDOWS:
            await self._grant_verifier_dir(user)
        resolved_user = self._resolve_user(user)
        if is_verifier and resolved_user is None and self.os != TaskOS.WINDOWS:
            resolved_user = 0
        runc_user = await self._runc_user_spec(resolved_user) if self._container_backend == "runc" else None
        command_env = {**dict(self._merge_env(env) or {}), **self._command_network_environment(is_verifier=is_verifier)}
        plan = _rust_call(
            "rootless_vm_harbor_env_exec_plan",
            {
                "command": command, "backend": self._container_backend, "is_verifier": is_verifier,
                "default_exec_timeout_sec": getattr(self, "_default_exec_timeout_sec", 900.0),
                "timeout_sec": float(timeout_sec) if timeout_sec is not None else None,
                "task_verifier_timeout_sec": getattr(self, "_task_verifier_timeout_sec", None),
                "verifier_timeout_multiplier": getattr(self, "_verifier_timeout_multiplier", 1.0),
                "has_virtual_time_shift": self._virtual_time_shift is not None,
                "runc_user": runc_user, "docker_user": str(resolved_user) if resolved_user is not None else None,
                "cwd": cwd, "command_env": command_env,
            },
        )
        try:
            result = await self._outer_exec(plan["outer_command"], timeout=float(plan["outer_timeout"]))
        except TimeoutError:
            return ExecResult(stdout="", stderr=f"command exceeded the {float(plan['timeout']):.0f}s guest-channel watchdog and was terminated (exit 124 semantics)", return_code=124)
        stdout, stderr = _decode(result.stdout, result.stdout_truncated), _decode(result.stderr, result.stderr_truncated)
        callback = self._output_callback()
        if callback is not None:
            if stdout:
                await callback(stdout, "stdout")
            if stderr:
                await callback(stderr, "stderr")
        return ExecResult(stdout=stdout, stderr=stderr, return_code=result.return_code)

    async def upload_file(self, source_path: Path | str, target_path: str):
        source = _checked_file(source_path, "upload source")
        transfer = f"/var/tmp/rootless-upload-{uuid.uuid4().hex}"
        await asyncio.to_thread(self._guest.upload, source, transfer)
        plan = _rust_call("rootless_vm_harbor_env_transfer_cmd", {"op": "upload_file", "backend": self._container_backend, "transfer": transfer, "target_path": target_path, "guest_rootfs": self._guest_rootfs, "mode": source.stat().st_mode & 0o7777})
        try:
            await self._checked_outer(plan["command"])
        finally:
            await self._outer_exec(plan["cleanup"], timeout=30.0)

    async def upload_dir(self, source_dir: Path | str, target_dir: str):
        source = Path(source_dir).expanduser().resolve(strict=True)
        if not source.is_dir():
            raise ValueError(f"upload source must be a directory: {source}")
        tid = uuid.uuid4().hex
        guest_tar, guest_dir = f"/var/tmp/rootless-upload-{tid}.tar.gz", f"/var/tmp/rootless-upload-{tid}"
        with tempfile.TemporaryDirectory(prefix="rootless-vm-upload-", dir=private_temporary_root(owner_root=self._state_root)) as temp_dir:
            host_tar = Path(temp_dir) / "payload.tar.gz"
            with tarfile.open(host_tar, "w:gz") as archive:
                for child in source.iterdir():
                    archive.add(child, arcname=child.name, recursive=True)
            await asyncio.to_thread(self._guest.upload, host_tar, guest_tar)
        plan = _rust_call("rootless_vm_harbor_env_transfer_cmd", {"op": "upload_dir", "backend": self._container_backend, "guest_tar": guest_tar, "guest_dir": guest_dir, "target_dir": target_dir, "guest_rootfs": self._guest_rootfs})
        try:
            await self._checked_outer(plan["command"], timeout=180.0)
        finally:
            await self._outer_exec(plan["cleanup"], timeout=30.0)

    async def download_file(self, source_path: str, target_path: Path | str):
        target = validate_host_path(Path(target_path).expanduser().absolute())
        plan = _rust_call("rootless_vm_harbor_env_transfer_cmd", {"op": "download_file", "backend": self._container_backend, "source_path": source_path, "transfer": f"/var/tmp/rootless-download-{uuid.uuid4().hex}", "guest_rootfs": self._guest_rootfs})
        if plan["copy_cmd"] is not None:
            await self._checked_outer(plan["copy_cmd"], timeout=120.0)
        target.parent.mkdir(parents=True, exist_ok=True)
        try:
            with tempfile.TemporaryDirectory(prefix=".rootless-vm-download-", dir=validate_host_path(target.parent)) as temp_dir:
                staged = Path(temp_dir) / "payload"
                await asyncio.to_thread(self._guest.download, plan["transfer"], staged, max_bytes=self._transfer_limit_bytes)
                os.replace(staged, target)
        finally:
            if plan["cleanup"] is not None:
                await self._outer_exec(plan["cleanup"], timeout=30.0)

    async def download_dir(self, source_dir: str, target_dir: Path | str):
        target = validate_host_path(Path(target_dir).expanduser().absolute())
        if target.is_symlink():
            raise ValueError(f"download target must not be a symbolic link: {target}")
        guest_dir = f"/var/tmp/rootless-download-{uuid.uuid4().hex}"
        guest_tar = f"{guest_dir}.tar.gz"
        plan = _rust_call("rootless_vm_harbor_env_transfer_cmd", {"op": "download_dir", "backend": self._container_backend, "source_dir": source_dir, "guest_dir": guest_dir, "guest_tar": guest_tar, "guest_rootfs": self._guest_rootfs})
        await self._checked_outer(plan["command"], timeout=180.0)
        try:
            with tempfile.TemporaryDirectory(prefix="rootless-vm-download-", dir=private_temporary_root(owner_root=self._state_root)) as temp_dir:
                host_tar = Path(temp_dir) / "payload.tar.gz"
                await asyncio.to_thread(self._guest.download, guest_tar, host_tar, max_bytes=self._transfer_limit_bytes)
                target.mkdir(parents=True, exist_ok=True)
                with tarfile.open(host_tar, "r:gz") as archive:
                    archive.extractall(target, filter="data")
        finally:
            await self._outer_exec(plan["cleanup"], timeout=30.0)
