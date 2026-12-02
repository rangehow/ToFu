"""Digest-addressed, offline-prepared VM images for fast repeated trials."""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import subprocess
import tarfile
import tempfile
import time
import uuid
from dataclasses import asdict, dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .host_paths import _host_path_context, private_temporary_root
from .qemu import QemuRuntime, _isolated_subprocess_env
from .session import NetworkMode, SandboxSession, SandboxSpec, qmp_start_timeout_sec

_SCHEMA = 4
_BUILD_CONTEXT_SCHEMA = 6
GUEST_NIC_SETUP = (
    'iface=; for path in /sys/class/net/*; do candidate=${path##*/}; '
    '[ -e "$path/device" ] && { iface=$candidate; break; }; done; '
    'test -n "$iface" && ip link set "$iface" up && '
    'ip address replace 10.0.2.15/24 dev "$iface" && '
    'ip route replace default via 10.0.2.2 dev "$iface"'
)
_MARKER = "prepared-image.json"
_DISK = "prepared.qcow2"


def sha256_file(path: Path) -> str:
    return str(_rust_call("rootless_vm_sha256_file", {"path": str(path), "home": str(Path.home())})["sha256"])


def _private_dir(path: Path) -> Path:
    return Path(_rust_call("rootless_vm_cache_private_dir", {**_host_path_context(), "path": os.fspath(path), "cwd": os.getcwd()})["path"])


def _build_context_digest(path: Path) -> tuple[str, int]:
    res = _rust_call("rootless_vm_cache_build_context_digest", {"path": str(path), "home": str(Path.home())})
    return str(res["digest"]), int(res["total_bytes"])


@dataclass(frozen=True)
class PreparedImageRecipe:
    schema: int
    base_disk_sha256: str
    payload_iso_sha256: str
    task_image: str
    python_runtime_image: str | None
    build_context_sha256: str | None = None
    runtime_backend: str = "runc"

    def _identity(self) -> dict[str, object]:
        return _rust_call("rootless_vm_cache_recipe_identity", asdict(self))

    def to_dict(self) -> dict[str, object]:
        return dict(self._identity()["to_dict"])

    @property
    def digest(self) -> str:
        return str(self._identity()["digest"])

    @property
    def prepared_image_reference(self) -> str:
        return str(self._identity()["prepared_image_reference"])


@dataclass(frozen=True)
class PreparedImageResult:
    disk: Path
    image_reference: str
    recipe_digest: str
    cache_hit: bool
    elapsed_sec: float
    runtime_backend: str
    guest_rootfs: str
    image_env: tuple[str, ...]
    image_workdir: str


@dataclass(frozen=True)
class PreparedImageSpec:
    runtime: QemuRuntime
    cache_root: Path
    base_disk: Path
    payload_iso: Path
    task_image: str
    python_runtime_image: str | None = None
    build_context: Path | None = None
    expected_base_disk_sha256: str | None = None
    expected_payload_iso_sha256: str | None = None
    memory_mib: int = 2048
    cpus: int = 2
    boot_timeout_sec: float = 360.0
    prepare_timeout_sec: float = 3600.0


class PreparedImageCache:
    """Prepare Docker images once, then reuse the immutable guest disk."""

    def __init__(self, spec: PreparedImageSpec):
        init = _rust_call(
            "rootless_vm_cache_init",
            {
                **_host_path_context(), "cwd": os.getcwd(), "prepare_timeout_sec": spec.prepare_timeout_sec,
                "cache_root": os.fspath(spec.cache_root), "base_disk": os.fspath(spec.base_disk),
                "payload_iso": os.fspath(spec.payload_iso), "task_image": spec.task_image,
                "python_runtime_image": spec.python_runtime_image,
                "build_context": os.fspath(spec.build_context) if spec.build_context is not None else None,
                "expected_base_disk_sha256": spec.expected_base_disk_sha256,
                "expected_payload_iso_sha256": spec.expected_payload_iso_sha256,
            },
        )
        self.spec = spec
        self.cache_root, self.base_disk, self.payload_iso = Path(init["cache_root"]), Path(init["base_disk"]), Path(init["payload_iso"])
        self.build_context = Path(init["build_context"]) if init["build_context"] else None
        self.recipe = PreparedImageRecipe(
            schema=int(init["schema"]), base_disk_sha256=str(init["base_disk_sha256"]),
            payload_iso_sha256=str(init["payload_iso_sha256"]), task_image=spec.task_image,
            python_runtime_image=spec.python_runtime_image, build_context_sha256=init["build_context_sha256"],
        )
        self.entry, self.disk, self.marker = Path(init["entry"]), Path(init["disk"]), Path(init["marker"])

    @property
    def guest_bundle(self) -> str:
        return f"/opt/rootless-prepared/{self.recipe.digest}"

    @property
    def guest_rootfs(self) -> str:
        return f"{self.guest_bundle}/rootfs"

    def _marker_payload(self, disk_sha256: str, image_config: dict[str, object]) -> dict[str, object]:
        return dict(_rust_call("rootless_vm_cache_marker_payload", {"schema": self.recipe.schema, "recipe": self.recipe.to_dict(), "digest": self.recipe.digest, "runtime_backend": self.recipe.runtime_backend, "disk_sha256": disk_sha256, "image_config": image_config}))

    def _load_marker(self) -> dict[str, object] | None:
        try:
            payload = json.loads(self.marker.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return None
        return payload if isinstance(payload, dict) else None

    def _cache_hit(self) -> bool:
        return bool(_rust_call("rootless_vm_cache_check_hit", {"entry": str(self.entry), "disk": str(self.disk), "marker": str(self.marker), "schema": self.recipe.schema, "recipe": self.recipe.to_dict(), "digest": self.recipe.digest, "runtime_backend": self.recipe.runtime_backend})["hit"])

    def _quarantine_invalid_entry(self) -> None:
        if self.entry.exists() or self.entry.is_symlink():
            os.replace(self.entry, self.cache_root / f".invalid-{self.recipe.digest}-{uuid.uuid4().hex}")

    @staticmethod
    def _checked_exec(session: SandboxSession, command: str, timeout: float) -> str:
        result = session.guest_agent.execute(command, timeout=timeout)
        if result.return_code != 0:
            raise RuntimeError(f"prepared-image command failed: {(result.stderr or result.stdout).decode(errors='replace').strip()}")
        return result.stdout.decode(errors="replace")

    def _prepare_guest(self, session: SandboxSession) -> dict[str, object]:
        prepare_timeout = self.spec.prepare_timeout_sec
        guest_context = f"/var/tmp/rootless-build-{uuid.uuid4().hex}" if self.build_context is not None else ""
        guest_tar, proxy_url = (f"{guest_context}.tar" if guest_context else ""), ""
        if self.build_context is not None:
            if session.egress_proxy is None or not session.egress_proxy.is_alive():
                raise RuntimeError("Dockerfile preparation requires the restricted egress proxy")
            proxy_url = session.egress_proxy.proxy_url
        scripts = _rust_call(
            "rootless_vm_cache_prepare_scripts",
            {
                "task_image": self.spec.task_image, "prepared_image_reference": self.recipe.prepared_image_reference,
                "guest_bundle": self.guest_bundle, "python_runtime_image": self.spec.python_runtime_image,
                "has_build_context": self.build_context is not None, "guest_context": guest_context,
                "guest_tar": guest_tar, "proxy_url": proxy_url,
            },
        )
        self._checked_exec(session, scripts["docker_wait"], 210.0)
        self._checked_exec(session, scripts["mount_load"], prepare_timeout)
        self._checked_exec(session, scripts["inspect_task"], 60.0)
        if self.build_context is not None:
            self._checked_exec(session, scripts["nic_setup"], 30.0)
            if _build_context_digest(self.build_context)[0] != self.recipe.build_context_sha256:
                raise RuntimeError("build_context changed after cache identity was computed")
            with tempfile.TemporaryDirectory(prefix="rootless-build-context-", dir=private_temporary_root(owner_root=self.cache_root)) as temp:
                archive_path = Path(temp) / "context.tar"
                with tarfile.open(archive_path, "w") as archive:
                    for child in sorted(self.build_context.iterdir(), key=lambda value: value.name):
                        archive.add(child, arcname=child.name, recursive=True)
                session.guest_agent.upload(archive_path, guest_tar)
            try:
                self._checked_exec(session, scripts["build_cmd"], prepare_timeout)
            finally:
                self._checked_exec(session, scripts["build_cleanup"], 60.0)
        else:
            self._checked_exec(session, scripts["build_cmd"], prepare_timeout if self.spec.python_runtime_image else 60.0)
        image_config = dict(_rust_call("rootless_vm_cache_parse_inspect", {"stdout": self._checked_exec(session, scripts["inspect_prepared"], 60.0)}))
        self._checked_exec(session, scripts["export_rootfs"], prepare_timeout)
        if self.build_context is not None:
            self._checked_exec(session, scripts["prune_builder"], 300.0)
        self._checked_exec(session, scripts["final_sync"], 120.0)
        return image_config

    def _build(self) -> None:
        sessions_root = _private_dir(self.cache_root / ".sessions")
        temp_entry = self.cache_root / f".building-{self.recipe.digest}-{uuid.uuid4().hex}"
        temp_entry.mkdir(mode=0o700)
        session = SandboxSession(
            SandboxSpec(
                runtime=self.spec.runtime, state_root=sessions_root, base_disk=self.base_disk,
                memory_mib=self.spec.memory_mib, cpus=self.spec.cpus, read_only_images=(self.payload_iso,),
                network=NetworkMode.PUBLIC if self.build_context is not None else NetworkMode.NONE,
            )
        )
        try:
            session.start(timeout=qmp_start_timeout_sec())
            session.wait_guest_agent(timeout=self.spec.boot_timeout_sec)
            image_config = self._prepare_guest(session)
            session.shutdown_guest(timeout=60.0)
            assert session.overlay is not None and self.spec.runtime.qemu_img is not None
            argv = _rust_call("rootless_vm_cache_rebase_argv", {"qemu_img": str(self.spec.runtime.qemu_img), "base_disk": str(self.base_disk), "overlay": str(session.overlay)})["argv"]
            rebased = subprocess.run(argv, capture_output=True, text=True, timeout=120, check=False, env=_isolated_subprocess_env())
            if rebased.returncode:
                raise RuntimeError("cannot publish prepared image backing chain: " + (rebased.stderr or rebased.stdout).strip())
            _rust_call(
                "rootless_vm_cache_marker_payload",
                {
                    "schema": self.recipe.schema, "recipe": self.recipe.to_dict(), "digest": self.recipe.digest,
                    "runtime_backend": self.recipe.runtime_backend, "image_config": image_config,
                    "publish_temp_entry": str(temp_entry), "publish_overlay": str(session.overlay),
                    "publish_entry": str(self.entry), "publish_cache_root": str(self.cache_root),
                },
            )
        finally:
            session.delete()
            if temp_entry.exists():
                with contextlib.suppress(OSError):
                    temp_entry.rmdir()

    def _result_from_marker(self, *, cache_hit: bool, started: float) -> PreparedImageResult:
        payload = self._load_marker()
        assert payload is not None and isinstance(payload["image_config"], dict)
        cfg = payload["image_config"]
        return PreparedImageResult(
            disk=self.disk, image_reference=self.recipe.prepared_image_reference, recipe_digest=self.recipe.digest,
            cache_hit=cache_hit, elapsed_sec=time.monotonic() - started, runtime_backend="runc",
            guest_rootfs=self.guest_rootfs, image_env=tuple(cfg.get("env") or ()), image_workdir=str(cfg.get("workdir") or "/"),
        )

    def prepare(self) -> PreparedImageResult:
        started = time.monotonic()
        locks = _private_dir(self.cache_root / ".locks")
        descriptor = os.open(locks / f"{self.recipe.digest}.lock", os.O_CREAT | os.O_RDWR, 0o600)
        with os.fdopen(descriptor, "r+") as lock:
            fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
            if self._cache_hit():
                return self._result_from_marker(cache_hit=True, started=started)
            self._quarantine_invalid_entry()
            self._build()
            if not self._cache_hit():
                raise RuntimeError("prepared-image cache failed post-build validation")
            return self._result_from_marker(cache_hit=False, started=started)
