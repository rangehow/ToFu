"""Command-line diagnostics for the rootless VM core."""

from __future__ import annotations

import argparse
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .base_disk import build_base_disk
from .harbor_runner import HarborRunSpec, harbor_argv, run_harbor
from .harness_profiles import harness_profile_ids
from .image_cache import PreparedImageCache, PreparedImageSpec
from .qemu import QemuRuntime, QemuUnavailableError


def _emit(kind: str, *, as_json: bool = False, **kwargs: object) -> int:
    out = _rust_call("rootless_vm_cli_format_output", {"kind": kind, "as_json": as_json, **kwargs})
    print(out["line"])
    return int(out["exit_code"])


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="python -m rootless_vm")
    sub = parser.add_subparsers(dest="command", required=True)
    doctor = sub.add_parser("doctor", help="launch a no-disk TCG VM and verify QMP")
    for flag in ("--qemu", "--qemu-img"):
        doctor.add_argument(flag)
    doctor.add_argument("--json", action="store_true")

    prepare = sub.add_parser("prepare", help="build or validate a digest-addressed offline task cache")
    for flag in ("--qemu", "--qemu-img", "--base-disk-sha256", "--payload-iso-sha256", "--python-runtime-image"):
        prepare.add_argument(flag)
    for flag in ("--cache-root", "--base-disk", "--payload-iso"):
        prepare.add_argument(flag, type=Path, required=True)
    prepare.add_argument("--task-image", required=True)
    prepare.add_argument("--memory-mib", type=int, default=2048)
    prepare.add_argument("--cpus", type=int, default=2)
    prepare.add_argument("--boot-timeout-sec", type=float, default=360.0)
    prepare.add_argument("--json", action="store_true")

    base = sub.add_parser("build-base", help="build and verify a checksum-locked Alpine qcow2 without root")
    for flag in ("--qemu", "--qemu-img"):
        base.add_argument(flag)
    for flag in ("--lock", "--output", "--cache-root", "--state-root"):
        base.add_argument(flag, type=Path, required=True)
    base.add_argument("--disk-size-gib", type=int, default=20)
    base.add_argument("--provision-timeout-sec", type=float, default=1200.0)
    base.add_argument("--verify-timeout-sec", type=float, default=360.0)
    base.add_argument("--json", action="store_true")

    run = sub.add_parser("run", help="run one Harbor task through the local rootless QEMU harness")
    run.add_argument("--harbor", default="harbor")
    for flag in ("--task-path", "--base-disk", "--payload-iso", "--state-root", "--cache-root", "--jobs-dir"):
        run.add_argument(flag, type=Path, required=True)
    for flag in ("--base-disk-sha256", "--payload-iso-sha256", "--task-image"):
        run.add_argument(flag, required=True)
    for flag in ("--python-runtime-image", "--job-name"):
        run.add_argument(flag)
    run.add_argument("--model", default="deepseek-v4-flash-meituan")
    run.add_argument("--harness", choices=harness_profile_ids(), default="tofu")
    for flag in ("--allow-guest-credentials", "--oracle", "--dry-run"):
        run.add_argument(flag, action="store_true")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    if args.command == "doctor":
        try:
            payload = QemuRuntime.discover(args.qemu, args.qemu_img).preflight().to_dict()
        except (OSError, ValueError, QemuUnavailableError) as exc:
            return _emit("error", as_json=args.json, error=str(exc))
        return _emit("ok", as_json=args.json, payload=payload)
    if args.command == "prepare":
        try:
            res = PreparedImageCache(
                PreparedImageSpec(
                    runtime=QemuRuntime.discover(args.qemu, args.qemu_img), cache_root=args.cache_root,
                    base_disk=args.base_disk, payload_iso=args.payload_iso, task_image=args.task_image,
                    python_runtime_image=args.python_runtime_image, expected_base_disk_sha256=args.base_disk_sha256,
                    expected_payload_iso_sha256=args.payload_iso_sha256, memory_mib=args.memory_mib,
                    cpus=args.cpus, boot_timeout_sec=args.boot_timeout_sec,
                )
            ).prepare()
        except (OSError, ValueError, RuntimeError, QemuUnavailableError) as exc:
            return _emit("error", as_json=args.json, error=str(exc))
        return _emit("ok", as_json=args.json, payload={"ok": True, "disk": str(res.disk), "image_reference": res.image_reference, "recipe_digest": res.recipe_digest, "cache_hit": res.cache_hit, "elapsed_sec": round(res.elapsed_sec, 3)})
    if args.command == "build-base":
        try:
            res = build_base_disk(
                lock_path=args.lock, output=args.output, cache_root=args.cache_root, state_root=args.state_root,
                runtime=QemuRuntime.discover(args.qemu, args.qemu_img), disk_size_gib=args.disk_size_gib,
                provision_timeout_sec=args.provision_timeout_sec, verify_timeout_sec=args.verify_timeout_sec,
            )
        except (OSError, ValueError, RuntimeError, QemuUnavailableError) as exc:
            return _emit("error", as_json=args.json, error=str(exc))
        return _emit("ok", as_json=args.json, payload={"ok": True, "disk": str(res.disk), "metadata": str(res.metadata), "sha256": res.sha256, "lock_sha256": res.lock_sha256, "verification": res.verification})
    if args.command == "run":
        spec = HarborRunSpec(
            harbor=args.harbor, task_path=args.task_path, base_disk=args.base_disk, base_disk_sha256=args.base_disk_sha256,
            image_iso=args.payload_iso, image_iso_sha256=args.payload_iso_sha256, image_reference=args.task_image,
            python_runtime_image=args.python_runtime_image, state_root=args.state_root, prepared_cache_root=args.cache_root,
            jobs_dir=args.jobs_dir, job_name=args.job_name, model=args.model, harness=args.harness,
            allow_guest_credentials=args.allow_guest_credentials, oracle=args.oracle,
        )
        try:
            argv_out = harbor_argv(spec)
            return _emit("dry_run", argv=argv_out) if args.dry_run else run_harbor(spec)
        except (OSError, ValueError, PermissionError) as exc:
            return _emit("error", error=str(exc))
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
