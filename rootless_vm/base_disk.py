"""Reproducible, offline provisioning for the rootless VM base disk."""

from __future__ import annotations

import hashlib
import io
import os
import random
import subprocess
import time
import urllib.request
import uuid
from dataclasses import dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .host_paths import _host_path_context
from .qemu import QemuRuntime, _isolated_subprocess_env
from .session import NetworkMode, SandboxSession, SandboxSpec


@dataclass(frozen=True)
class LockedDownload:
    name: str
    url: str
    digest: str
    algorithm: str
    size: int


@dataclass(frozen=True)
class BaseDiskLock:
    image: LockedDownload
    packages: tuple[LockedDownload, ...]
    digest: str


@dataclass(frozen=True)
class BaseDiskBuildResult:
    disk: Path
    metadata: Path
    sha256: str
    lock_sha256: str
    verification: str


def _private_dir(value: str | os.PathLike[str], label: str) -> Path:
    return Path(_rust_call("rootless_vm_base_disk_private_dir", {**_host_path_context(), "path": os.fspath(value), "label": label, "cwd": os.getcwd()})["path"])


def _digest(path: Path, algorithm: str) -> str:
    return str(_rust_call("rootless_vm_base_disk_digest", {"path": str(path), "algorithm": algorithm})["digest"])


def load_base_disk_lock(path: str | os.PathLike[str]) -> BaseDiskLock:
    res = _rust_call("rootless_vm_base_disk_load_lock", {"path": os.fspath(path), "home": str(Path.home())})
    return BaseDiskLock(image=LockedDownload(**res["image"]), packages=tuple(LockedDownload(**r) for r in res["packages"]), digest=str(res["digest"]))


def _fetch(source: LockedDownload, cache: Path) -> Path:
    target = cache / source.name
    if target.is_symlink():
        raise ValueError(f"download cache entry must not be a symlink: {target}")
    if target.is_file():
        if target.stat().st_size == source.size and _digest(target, source.algorithm) == source.digest:
            target.chmod(0o600)
            return target
        raise ValueError(f"download cache entry failed its lock: {target}")
    error: Exception | None = None
    for attempt in range(5):
        partial = cache / f".{source.name}.{uuid.uuid4().hex}.partial"
        try:
            req = urllib.request.Request(source.url, headers={"User-Agent": "rootless-vm-base-builder/1"})
            value, total = hashlib.new(source.algorithm), 0
            with urllib.request.urlopen(req, timeout=120) as resp, partial.open("xb") as stream:
                while chunk := resp.read(1024 * 1024):
                    total += len(chunk)
                    if total > source.size:
                        raise RuntimeError(f"download exceeds locked size: {source.name}")
                    value.update(chunk)
                    stream.write(chunk)
            if total != source.size or value.hexdigest() != source.digest:
                raise RuntimeError(f"download failed its lock: {source.name}")
            partial.chmod(0o600)
            os.replace(partial, target)
            return target
        except Exception as exc:
            error = exc
            partial.unlink(missing_ok=True)
            if attempt + 1 < 5:
                time.sleep(min(20.0, 2.0**attempt) + random.random())
    assert error is not None
    raise RuntimeError(f"could not fetch {source.name}: {error}") from error


def write_offline_seed_iso(
    output: str | os.PathLike[str], packages: tuple[tuple[LockedDownload, Path], ...], *, instance_id: str
) -> Path:
    try:
        import pycdlib
    except ImportError as exc:
        raise RuntimeError("pycdlib is required; install evaluations/swebench/requirements.txt") from exc
    plan = _rust_call(
        "rootless_vm_base_disk_seed_plan",
        {
            **_host_path_context(), "cwd": os.getcwd(), "output": os.fspath(output), "instance_id": instance_id,
            "packages": [{"name": src.name, "digest": src.digest, "path": str(p)} for src, p in packages],
        },
    )
    output_path = Path(plan["output_path"])
    image = pycdlib.PyCdlib()
    try:
        image.new(interchange_level=3, joliet=3, rock_ridge="1.09", vol_ident="cidata")
        image.add_directory(iso_path="/PACKAGES", rr_name="packages", joliet_path="/packages")
        for iso_path, rr_name, joliet_path, text in (
            ("/USER_DAT.;1", "user-data", "/user-data", plan["user_data"]),
            ("/META_DAT.;1", "meta-data", "/meta-data", plan["meta_data"]),
            ("/PACKAGES/SHA256SUM.;1", "SHA256SUMS", "/packages/SHA256SUMS", plan["sums"]),
        ):
            raw = text.encode("utf-8")
            image.add_fp(io.BytesIO(raw), len(raw), iso_path=iso_path, rr_name=rr_name, joliet_path=joliet_path)
        for entry in plan["file_entries"]:
            image.add_file(entry["path"], iso_path=entry["iso_path"], rr_name=entry["rr_name"], joliet_path=entry["joliet_path"])
        image.write(str(output_path))
    finally:
        image.close()
    output_path.chmod(0o600)
    return output_path


def _qemu_img(runtime: QemuRuntime, arguments: list[str], *, timeout: float) -> None:
    assert runtime.qemu_img is not None
    res = subprocess.run([str(runtime.qemu_img), *arguments], capture_output=True, text=True, timeout=timeout, check=False, env=_isolated_subprocess_env())
    if res.returncode:
        raise RuntimeError(f"qemu-img failed ({res.returncode}): {(res.stderr or res.stdout).strip()[-2000:]}")


def _verify_disk(runtime: QemuRuntime, disk: Path, state_root: Path, verify_script: str, *, timeout: float) -> str:
    with SandboxSession(SandboxSpec(runtime=runtime, state_root=state_root, base_disk=disk, memory_mib=2048, cpus=2, network=NetworkMode.NONE)) as session:
        session.start(timeout=30)
        session.wait_guest_agent(timeout=timeout)
        res = session.guest_agent.execute(verify_script, timeout=240)
        if res.return_code:
            detail = (res.stdout + res.stderr).decode(errors="replace")[-2000:]
            serial = session.serial_log.read_text(errors="replace")[-6000:]
            raise RuntimeError(f"base disk verification failed: {detail}; serial tail: {serial}")
        verification = res.stdout.decode(errors="replace").strip()
        session.shutdown_guest(timeout=120)
        return verification


def build_base_disk(
    *, lock_path: str | os.PathLike[str], output: str | os.PathLike[str],
    cache_root: str | os.PathLike[str], state_root: str | os.PathLike[str],
    runtime: QemuRuntime, disk_size_gib: int = 20, provision_timeout_sec: float = 1200, verify_timeout_sec: float = 360,
) -> BaseDiskBuildResult:
    """Build and verify a standalone qcow2 using only unprivileged QEMU TCG."""
    plan = _rust_call(
        "rootless_vm_base_disk_build_plan",
        {**_host_path_context(), "cwd": os.getcwd(), "output": os.fspath(output), "cache_root": os.fspath(cache_root), "state_root": os.fspath(state_root), "disk_size_gib": disk_size_gib, "has_qemu_img": runtime.qemu_img is not None},
    )
    output_root, target, metadata, cache, state = Path(plan["output_root"]), Path(plan["target"]), Path(plan["metadata"]), Path(plan["cache"]), Path(plan["state"])
    lock = load_base_disk_lock(lock_path)
    runtime.preflight()
    cloud_image = _fetch(lock.image, cache)
    packages = tuple((source, _fetch(source, cache)) for source in lock.packages)
    token = uuid.uuid4().hex
    seed, candidate = state / f"seed-{token}.iso", output_root / f".{target.name}.{token}.partial"
    try:
        write_offline_seed_iso(seed, packages, instance_id=f"rootless-vm-base-{lock.digest[:24]}")
        with SandboxSession(SandboxSpec(runtime=runtime, state_root=state, base_disk=cloud_image, disk_virtual_size_gib=disk_size_gib, read_only_images=(seed,), memory_mib=2048, cpus=4, network=NetworkMode.NONE)) as session:
            session.start(timeout=30)
            assert session.process is not None and session.overlay is not None
            try:
                return_code = session.process.wait(timeout=provision_timeout_sec)
            except subprocess.TimeoutExpired as exc:
                raise TimeoutError(f"offline base disk provisioning timed out; serial tail: {session.serial_log.read_text(errors='replace')[-4000:]}") from exc
            if return_code:
                raise RuntimeError(f"offline base disk provisioning exited {return_code}; serial tail: {session.serial_log.read_text(errors='replace')[-4000:]}")
            _qemu_img(runtime, ["convert", "-f", "qcow2", "-O", "qcow2", str(session.overlay), str(candidate)], timeout=600)
        candidate.chmod(0o600)
        verification = _verify_disk(runtime, candidate, state, plan["verify_script"], timeout=verify_timeout_sec)
        disk_sha256 = _digest(candidate, "sha256")
        os.replace(candidate, target)
        _rust_call(
            "rootless_vm_base_disk_publish_metadata",
            {
                "metadata_path": str(metadata),
                "payload": {
                    "schema": 1, "disk": target.name, "sha256": disk_sha256, "lock_sha256": lock.digest,
                    "source_image": lock.image.url, "source_image_sha512": lock.image.digest, "packages": len(lock.packages),
                    "disk_size_gib": disk_size_gib, "qemu_version": ".".join(map(str, runtime.version())),
                    "network_during_guest_provisioning": "none", "verification": verification,
                },
            },
        )
        return BaseDiskBuildResult(disk=target, metadata=metadata, sha256=disk_sha256, lock_sha256=lock.digest, verification=verification)
    finally:
        seed.unlink(missing_ok=True)
        candidate.unlink(missing_ok=True)
