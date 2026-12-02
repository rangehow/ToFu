#!/usr/bin/env python3
"""Prepare and run all Terminal-Bench 2.1 tasks without host Docker or root."""

from __future__ import annotations

import argparse
import concurrent.futures
import copy
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import time
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any


PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from rootless_vm.harness_profiles import (  # noqa: E402
    HarnessProfile, harness_profile, harness_profile_ids, harness_profiles, profile_for_agent,
)
from rootless_vm.host_paths import child_storage_environment, validate_host_path  # noqa: E402
from rootless_vm.trajectory import (  # noqa: E402
    host_audit_to_atif, validate_atif, write_collected_trajectory,
)
from runtime_guards import probe_system_resources  # noqa: E402

DATASET_COMMIT = "7131e4375048a0e408a8fb404b5f499d726b695b"
TASK_COUNT = 89
LEADERBOARD_MINIMUM_ATTEMPTS = 5
TASK_CHECKSUMS_PATH = PROJECT_ROOT / "evaluations" / "terminal_bench_21_task_checksums.json"
ASSET_SCHEMA = 2
INDEX_SCHEMA = 1
_PRINT_LOCK = threading.Lock()
_DEFAULT_TRIAL_CONCURRENCY_HARD_CEILING = 4
_QEMU_HOST_OVERHEAD_MIB = 512
_HOST_MEMORY_RESERVE_MIN_MIB = 2 * 1024
_HOST_DISK_RESERVE_MIN_MIB = 8 * 1024
_VALID_SCORE_LABELS = frozenset({"passed", "model_semantic", "model_timeout", "model_environment_damage"})
_PROVENANCE_ARG_NAMES = (
    "expected_agent_name", "expected_agent_version", "expected_reasoning_effort",
    "expected_temperature", "expected_top_p", "expected_max_rounds",
    "expected_context_checkpoint_tokens", "expected_max_output_tokens",
    "expected_context_window_tokens", "expected_environment_import_path", "expected_base_disk_sha256",
)


def _call_rust(op: str, payload: dict[str, Any], *, sanitize: bool = False) -> Any:
    if str(PROJECT_ROOT) not in sys.path:
        sys.path.insert(0, str(PROJECT_ROOT))
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f"scripts.rootless_terminal_bench_21.{op}", payload, sanitize=sanitize)


def _say(message: str) -> None:
    with _PRINT_LOCK:
        print(message, flush=True)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(4 * 1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _private_dir(value: str | os.PathLike[str]) -> Path:
    candidate = validate_host_path(Path(value).expanduser().absolute())
    if candidate.is_symlink():
        raise ValueError(f"private directory must not be a symlink: {candidate}")
    if candidate.exists():
        path = candidate.resolve(strict=True)
        if not path.is_dir():
            raise ValueError(f"not a directory: {path}")
        if path.stat().st_mode & 0o077:
            raise PermissionError(f"directory is group/world accessible: {path}")
    else:
        candidate.mkdir(parents=True, mode=0o700)
        path = candidate.resolve(strict=True)
    return path


def _executable(value: str | os.PathLike[str]) -> Path:
    path = Path(value).expanduser().resolve(strict=True)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise ValueError(f"not an executable: {path}")
    return path


def _atomic_json(path: Path, payload: object) -> None:
    temporary = path.with_name(f".{path.name}.{uuid.uuid4().hex}.partial")
    temporary.write_text(json.dumps(payload, ensure_ascii=False, sort_keys=True, indent=2) + "\n", encoding="utf-8")
    temporary.chmod(0o600)
    os.replace(temporary, path)


def _run(command: list[str], *, timeout: float | None = None) -> str:
    environment = {**os.environ, **child_storage_environment(PROJECT_ROOT / ".eval-runs" / ".preparation")}
    result = subprocess.run(command, capture_output=True, text=True, timeout=timeout, check=False, env=environment)
    if result.returncode:
        detail = (result.stderr or result.stdout).strip()[-2000:]
        raise RuntimeError(f"command failed ({result.returncode}): {detail}")
    return result.stdout


def _repository_without_tag(reference: str) -> str:
    return str(_call_rust("repository_without_tag", {"reference": reference}))


def _registry_candidates(image: str, mirrors: tuple[str, ...]) -> tuple[str, ...]:
    return tuple(_call_rust("registry_candidates", {"image": image, "mirrors": list(mirrors)}))


def _resolve_registry_image(crane: Path, image: str, mirrors: tuple[str, ...]) -> tuple[str, str, dict[str, Any]]:
    errors: list[str] = []
    for candidate in _registry_candidates(image, mirrors):
        try:
            manifest_digest = _run([str(crane), "digest", "--platform", "linux/amd64", candidate], timeout=180).strip()
            if not manifest_digest.startswith("sha256:"):
                raise RuntimeError(f"registry returned invalid digest for {candidate}")
            pinned = f"{_repository_without_tag(candidate)}@{manifest_digest}"
            manifest = json.loads(_run([str(crane), "manifest", "--platform", "linux/amd64", pinned], timeout=180))
            if candidate != image:
                _say(f"MIRROR {image} via {candidate.split('/', 1)[0]}")
            return candidate, pinned, manifest
        except (RuntimeError, json.JSONDecodeError) as exc:
            errors.append(f"{candidate}: {exc}")
    raise RuntimeError(f"could not resolve registry image {image}; " + " | ".join(errors)[-4000:])


@dataclass(frozen=True)
class Task:
    name: str
    path: Path
    image: str
    cpus: int
    memory_mib: int
    agent_timeout_sec: float
    verifier_timeout_sec: float
    storage_mib: int = 10 * 1024


def _task_to_dict(task: Task) -> dict[str, Any]:
    return {"name": task.name, "path": str(task.path), "image": task.image, "cpus": task.cpus,
            "memory_mib": task.memory_mib, "agent_timeout_sec": task.agent_timeout_sec,
            "verifier_timeout_sec": task.verifier_timeout_sec, "storage_mib": task.storage_mib}


def _task_from_dict(r: dict[str, Any]) -> Task:
    return Task(r["name"], Path(r["path"]), r["image"], int(r["cpus"]), int(r["memory_mib"]),
                float(r["agent_timeout_sec"]), float(r["verifier_timeout_sec"]), int(r["storage_mib"]))


def _load_tasks(tasks_root_value: str | os.PathLike[str]) -> list[Task]:
    rows = _call_rust("load_tasks", {
        "tasks_root": os.path.expanduser(os.fspath(tasks_root_value)),
        "dataset_commit": DATASET_COMMIT, "task_count": TASK_COUNT,
    })
    return [_task_from_dict(row) for row in rows]


def _load_frozen_task_checksums(tasks: list[Task]) -> dict[str, str]:
    return _call_rust("load_frozen_task_checksums", {
        "checksums_path": str(TASK_CHECKSUMS_PATH), "dataset_commit": DATASET_COMMIT,
        "expected_names": [task.name for task in tasks],
    })


def _valid_asset(task: Task, task_dir: Path) -> dict[str, Any] | None:
    return _call_rust("valid_asset", {
        "task_name": task.name, "task_image": task.image, "task_dir": str(task_dir), "asset_schema": ASSET_SCHEMA,
    })


def _prepare_one(
    task: Task, *, assets_root: Path, crane: Path, archive_tool: Path,
    genisoimage: Path | None, registry_mirrors: tuple[str, ...],
) -> dict[str, Any]:
    started, task_dir = time.monotonic(), assets_root / task.name
    if task_dir.is_symlink():
        raise ValueError(f"asset directory must not be a symlink: {task_dir}")
    task_dir.mkdir(mode=0o700, exist_ok=True)
    existing = _valid_asset(task, task_dir)
    if existing is not None:
        _say(f"ASSET HIT {task.name}")
        return existing
    registry_source, pinned, manifest = _resolve_registry_image(crane, task.image, registry_mirrors)
    manifest_digest = pinned.rsplit("@", 1)[1]
    config_digest = manifest.get("config", {}).get("digest")
    if not isinstance(config_digest, str) or not config_digest.startswith("sha256:"):
        raise RuntimeError(f"image manifest has no config digest: {task.image}")
    token = uuid.uuid4().hex
    oci_path, tar_path, iso_path = (task_dir / f".oci.{token}.partial", task_dir / f".task-image.{token}.tar.partial", task_dir / f".task-image.{token}.iso.partial")
    staging = task_dir / f".staging.{token}"
    staging.mkdir(mode=0o700)
    staged_tar = staging / "task-image.tar"
    try:
        _say(f"PULL {task.name} {manifest_digest}")
        _run([str(crane), "pull", "--platform", "linux/amd64", "--format", "oci", pinned, str(oci_path)], timeout=7200)
        index_path = oci_path / "index.json"
        index = _call_rust("validate_and_annotate_oci_index", {
            "index": json.loads(index_path.read_text(encoding="utf-8")),
            "manifest_digest": manifest_digest, "task_image": task.image,
        })
        _atomic_json(index_path, index)
        _run([str(archive_tool), "-cf", str(tar_path), "-C", str(oci_path), "."], timeout=7200)
        tar_digest = _sha256(tar_path)
        if genisoimage is None:
            from evaluations.swebench.images import write_payload_iso
            write_payload_iso(tar_path, iso_path)
        else:
            os.link(tar_path, staged_tar)
            _run([str(genisoimage), "-quiet", "-o", str(iso_path), "-iso-level", "3", "-J", "-R", str(staged_tar)], timeout=7200)
        iso_digest, final_iso = _sha256(iso_path), task_dir / "task-image.iso"
        os.replace(iso_path, final_iso)
        final_iso.chmod(0o600)
        iso_bytes = final_iso.stat().st_size
        metadata = _call_rust("build_asset_metadata", {
            "asset_schema": ASSET_SCHEMA, "task_name": task.name, "task_path": str(task.path),
            "task_image": task.image, "registry_source": registry_source, "manifest_digest": manifest_digest,
            "config_digest": config_digest, "tar_digest": tar_digest, "iso_digest": iso_digest, "iso_bytes": iso_bytes,
        })
        _atomic_json(task_dir / "asset.json", metadata)
        _say(f"ASSET OK {task.name} {iso_bytes / 2**20:.1f} MiB {time.monotonic() - started:.1f}s")
        return metadata
    finally:
        for path in (staged_tar, tar_path, iso_path):
            try:
                path.unlink()
            except FileNotFoundError:
                pass
        try:
            staging.rmdir()
        except FileNotFoundError:
            pass
        if oci_path.exists():
            if oci_path.is_symlink() or oci_path.parent != task_dir:
                raise RuntimeError("refusing unsafe OCI staging cleanup")
            shutil.rmtree(oci_path)


def prepare_assets(args: argparse.Namespace) -> int:
    all_tasks = _load_tasks(args.tasks_root)
    tasks = _select_tasks(all_tasks, getattr(args, "task", None))
    assets_root = _private_dir(args.assets_root)
    crane, archive_tool = _executable(args.crane), _executable(args.archive_tool)
    genisoimage = _executable(args.genisoimage) if args.genisoimage else None
    registry_mirrors = tuple(getattr(args, "registry_mirror", ()) or ())
    worker_count = args.workers
    if worker_count is None:
        worker_count, resource_budget = _adaptive_trial_concurrency(tasks, assets_root)
        resource_budget.pop("resolved_trial_concurrency", None)
        resource_budget.update({"operation": "prepare-assets", "resolved_worker_count": worker_count})
        evidence_path = assets_root / "prepare-assets.resources.json"
        _atomic_json(evidence_path, resource_budget)
        _say(f"RESOURCE DEFAULT workers={worker_count} evidence={evidence_path}")
    completed: dict[str, dict[str, Any]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=worker_count) as pool:
        futures = {pool.submit(_prepare_one, t, assets_root=assets_root, crane=crane, archive_tool=archive_tool,
                               genisoimage=genisoimage, registry_mirrors=registry_mirrors): t for t in tasks}
        for future in concurrent.futures.as_completed(futures):
            completed[futures[future].image] = future.result()
            _say(f"PROGRESS {len(completed)}/{len(tasks)}")
    index_payload = _call_rust("build_assets_index", {
        "all_tasks": [_task_to_dict(t) for t in all_tasks], "completed": completed,
        "assets_root": str(assets_root), "asset_schema": ASSET_SCHEMA, "index_schema": INDEX_SCHEMA,
    })
    _atomic_json(assets_root / "index.json", index_payload)
    _say(f"INDEX OK {assets_root / 'index.json'} ({len(index_payload['images'])} images)")
    return 0


def _resolve_concurrency(trials: int, agents: int | None) -> tuple[int, int]:
    t, a = _call_rust("resolve_concurrency", {"trials": trials, "agents": agents})
    return int(t), int(a)


def _adaptive_trial_concurrency(tasks: list[Task], probe_root: Path) -> tuple[int, dict[str, Any]]:
    if not tasks:
        raise ValueError("at least one Terminal-Bench task is required")
    probe_environment = dict(os.environ)
    probe_environment["TOFU_DATA_DIR"] = str(probe_root)
    snapshot_dict, probe_error_type = None, None
    try:
        snapshot_dict = probe_system_resources(probe_environment).as_dict()
    except Exception as exc:
        probe_error_type = type(exc).__name__
    res = _call_rust("adaptive_trial_concurrency", {
        "tasks": [_task_to_dict(t) for t in tasks], "snapshot": snapshot_dict, "probe_error_type": probe_error_type,
    })
    return int(res["concurrency"]), res["evidence"]


def _select_tasks(tasks: list[Task], requested_values: list[str] | None) -> list[Task]:
    rows = _call_rust("select_tasks", {"tasks": [_task_to_dict(t) for t in tasks], "requested": requested_values})
    return [_task_from_dict(row) for row in rows]


def write_config(args: argparse.Namespace) -> int:
    tasks, profile = _load_tasks(args.tasks_root), harness_profile(args.harness)
    args_dict = {k: getattr(args, k, None) for k in (
        "job_name", "attempts", "concurrency", "agent_concurrency", "max_retries", "egress_max_gib",
        "egress_global_concurrency", "model", "harness", "allow_guest_credentials", "reasoning_effort",
        "temperature", "top_p", "max_rounds", "max_output_tokens", "context_checkpoint_tokens",
        "dispatch_max_retries", "global_dispatch_concurrency", "runtime_timeout_multiplier",
        "verifier_timeout_multiplier", "virtual_time_shift", "task",
    )}
    validated = _call_rust("validate_write_config", {
        "args": args_dict, "profile": profile.to_dict(), "tasks": [_task_to_dict(t) for t in tasks],
    })
    selected_tasks = [_task_from_dict(row) for row in validated["selected_tasks"]]
    control_root, assets_root, state_root, cache_root, jobs_dir = (
        _private_dir(args.control_root), _private_dir(args.assets_root), _private_dir(args.state_root),
        _private_dir(args.cache_root), _private_dir(args.jobs_dir),
    )
    resource_budget, requested_trial_concurrency = None, args.concurrency
    if requested_trial_concurrency is None:
        requested_trial_concurrency, resource_budget = _adaptive_trial_concurrency(selected_tasks, state_root)
    trial_concurrency, agent_concurrency = _resolve_concurrency(requested_trial_concurrency, args.agent_concurrency)
    base_disk, qemu, qemu_img = Path(args.base_disk).expanduser().resolve(strict=True), _executable(args.qemu), _executable(args.qemu_img)
    if not (assets_root / "index.json").is_file():
        raise ValueError("image store is not prepared")
    config = _call_rust("build_write_config", {
        "args": args_dict, "profile": profile.to_dict(), "validated": validated,
        "trial_concurrency": trial_concurrency, "agent_concurrency": agent_concurrency,
        "paths": {
            "control_root": str(control_root), "assets_root": str(assets_root), "state_root": str(state_root),
            "cache_root": str(cache_root), "jobs_dir": str(jobs_dir), "base_disk": str(base_disk),
            "base_disk_sha256": _sha256(base_disk), "qemu": str(qemu), "qemu_img": str(qemu_img),
        },
    })
    output = control_root / f"{args.job_name}.json"
    if resource_budget is not None:
        resource_budget["resolved_agent_concurrency"] = agent_concurrency
        evidence_path = control_root / f"{args.job_name}.resources.json"
        _atomic_json(evidence_path, resource_budget)
        _say(f"RESOURCE DEFAULT trials={trial_concurrency} agents={agent_concurrency} evidence={evidence_path}")
    _atomic_json(output, config)
    print(output)
    return 0


def list_harnesses(_args: argparse.Namespace) -> int:
    print(json.dumps({"schema": 1, "harnesses": [row.to_dict() for row in harness_profiles()]}, ensure_ascii=False, indent=2))
    return 0


def prepare_cache(args: argparse.Namespace) -> int:
    from rootless_vm.image_cache import PreparedImageCache, PreparedImageSpec
    from rootless_vm.image_store import resolve_image_store
    from rootless_vm.qemu import QemuRuntime

    tasks = _select_tasks(_load_tasks(args.tasks_root), getattr(args, "task", None))
    assets_root, cache_root = _private_dir(args.assets_root), _private_dir(args.cache_root)
    base_disk = Path(args.base_disk).expanduser().resolve(strict=True)
    runtime, base_sha256, worker_count = QemuRuntime.discover(args.qemu, args.qemu_img), _sha256(base_disk), args.workers
    if worker_count is None:
        worker_count, resource_budget = _adaptive_trial_concurrency(tasks, cache_root)
        resource_budget.pop("resolved_trial_concurrency", None)
        resource_budget.update({"operation": "prepare-cache", "resolved_worker_count": worker_count})
        evidence_path = cache_root / "prepare-cache.resources.json"
        _atomic_json(evidence_path, resource_budget)
        _say(f"RESOURCE DEFAULT workers={worker_count} evidence={evidence_path}")

    def one(task: Task):
        iso, iso_sha256, loaded_reference = resolve_image_store(str(assets_root), task.image)
        result = PreparedImageCache(PreparedImageSpec(
            runtime=runtime, cache_root=cache_root, base_disk=base_disk, payload_iso=iso,
            task_image=loaded_reference, expected_base_disk_sha256=base_sha256,
            expected_payload_iso_sha256=iso_sha256, memory_mib=max(512, task.memory_mib),
            cpus=max(2, task.cpus), boot_timeout_sec=360, prepare_timeout_sec=args.prepare_timeout_sec,
        )).prepare()
        _say(f"CACHE {'HIT' if result.cache_hit else 'OK'} {task.name} {result.disk.stat().st_size / 2**20:.1f} MiB {result.elapsed_sec:.1f}s")
        return task.name

    completed = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=worker_count) as pool:
        for future in concurrent.futures.as_completed([pool.submit(one, task) for task in tasks]):
            future.result()
            completed += 1
            _say(f"CACHE PROGRESS {completed}/{len(tasks)}")
    return 0


def _validate_config_tasks(config: Path) -> None:
    parsed = _call_rust("validate_config_tasks_parse", {"config": str(config)})
    task_paths = [Path(p) for p in parsed["task_paths"]]
    available = {task.path for task in _load_tasks(Path(parsed["parent"]))}
    missing = set(task_paths) - available
    if missing:
        raise ValueError(f"Harbor config contains unknown task paths: {sorted(missing)}")


def run_config(args: argparse.Namespace) -> int:
    harbor = _executable(args.harbor)
    config = validate_host_path(Path(args.config).expanduser().absolute()).resolve(strict=True)
    _validate_config_tasks(config)
    environment = (json.loads(config.read_text(encoding="utf-8")).get("environment") or {})
    if environment.get("import_path") == "rootless_vm.harbor_environment:RootlessQemuEnvironment":
        from rootless_vm.storage_probe import require_storage
        kwargs = environment.get("kwargs") or {}
        roots = [Path(kwargs.get("state_root") or PROJECT_ROOT / ".rootless-vm-state")]
        if kwargs.get("prepared_cache_root"):
            roots.append(Path(kwargs["prepared_cache_root"]))
        for root in roots:
            require_storage(validate_host_path(root.expanduser().absolute()))
    project_root = Path(__file__).resolve().parents[1]
    env = os.environ.copy()
    existing = env.get("PYTHONPATH")
    env.update(child_storage_environment(config.parent))
    env["PYTHONPATH"] = str(project_root) + (os.pathsep + existing if existing else "")
    process = subprocess.Popen([str(harbor), "run", "--config", str(config), "--yes"], cwd=project_root, env=env, start_new_session=True)
    try:
        return process.wait()
    except KeyboardInterrupt:
        try:
            os.killpg(process.pid, signal.SIGINT)
        except ProcessLookupError:
            pass
        for signum in (signal.SIGTERM, signal.SIGKILL):
            try:
                return process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(process.pid, signum)
                except ProcessLookupError:
                    pass
        process.wait()
        return 130


def run_series(args: argparse.Namespace) -> int:
    configs = [Path(value).expanduser().resolve(strict=True) for value in args.config]
    if len(set(configs)) != len(configs):
        raise ValueError("run-series config paths must be unique")
    for index, config in enumerate(configs, start=1):
        _say(f"SERIES START {index}/{len(configs)} {config.name}")
        exit_code = run_config(argparse.Namespace(harbor=args.harbor, config=str(config)))
        _say(f"SERIES END {index}/{len(configs)} exit={exit_code} {config.name}")
        if exit_code:
            return exit_code
    return 0


def _verifier_failure_signatures(verifier_text: str) -> list[str]:
    return _call_rust("verifier_failure_signatures", {"verifier_text": verifier_text})


def _host_transcript_path(trial_dir: Path) -> Path:
    generic = trial_dir / "agent" / "host-dispatch-transcript.json"
    return generic if generic.is_file() else trial_dir / "agent" / "tofu-host-transcript.json"


def _transcript_audit(trial_dir: Path) -> tuple[list[str], int, dict[str, int]]:
    res = _call_rust("transcript_audit", {"trial_dir": str(trial_dir)})
    return res["models"], int(res["raw_reasoning"]), res["metrics"]


def _route_audit(trial_dir: Path) -> tuple[list[str], int]:
    models, raw_reasoning, _ = _transcript_audit(trial_dir)
    return models, raw_reasoning


def _root_cause_attribution(row: dict[str, Any]) -> dict[str, Any]:
    return _call_rust("root_cause_attribution", {"row": row}, sanitize=True)


def _classify_trial(trial: dict[str, Any], trial_dir: Path, expected_model: str) -> dict[str, Any]:
    cfg = trial.get("config") if isinstance(trial.get("config"), dict) else {}
    agent_cfg = cfg.get("agent") if isinstance(cfg.get("agent"), dict) else {}
    agent_info = trial.get("agent_info") if isinstance(trial.get("agent_info"), dict) else {}
    ident = agent_cfg.get("name") or agent_info.get("name")
    configured = profile_for_agent(str(ident) if ident else None)
    return _call_rust("classify_trial", {
        "trial": trial, "trial_dir": str(trial_dir), "expected_model": expected_model,
        "configured_profile": configured.to_dict() if configured is not None else None,
    }, sanitize=True)


def _profile_provenance_defaults(profile: HarnessProfile) -> dict[str, Any]:
    return _call_rust("profile_provenance_defaults", {"profile": profile.to_dict()})


def _provenance_context(args: argparse.Namespace) -> tuple[dict[str, Any], dict[str, Any], str | None]:
    expected_args = {n: getattr(args, n, None) for n in _PROVENANCE_ARG_NAMES if getattr(args, n, None) is not None}
    harness = getattr(args, "harness", None)
    profile = harness_profile(harness) if harness is not None else None
    defaults = _profile_provenance_defaults(profile) if profile is not None else {}
    expected_ver = expected_args.get("expected_agent_version")
    ver_str = str(expected_ver) if expected_ver is not None else (
        str(profile.agent_version) if profile is not None and profile.agent_version is not None else None)
    return expected_args, defaults, ver_str


def _provenance_mismatches(row: dict[str, Any], args: argparse.Namespace) -> list[str]:
    expected_args, profile_defaults, _ = _provenance_context(args)
    return _call_rust("provenance_mismatches", {
        "row": row, "expected_args": expected_args, "profile_defaults": profile_defaults,
    }, sanitize=True)


def _agent_version_score_compatible(row: dict[str, Any], expected_version: str) -> bool:
    return bool(_call_rust("agent_version_score_compatible", {"row": row, "expected_version": expected_version}, sanitize=True))


def _observations(args: argparse.Namespace) -> list[dict[str, Any]]:
    return _call_rust("load_observations", {
        "jobs": [os.path.expanduser(str(j)) for j in args.jobs],
        "expected_model": args.expected_model,
        "profiles": [p.to_dict() for p in harness_profiles()],
    })


def analyze(args: argparse.Namespace) -> int:
    payload = _call_rust("analyze", {"observations": _observations(args), "expected_model": args.expected_model}, sanitize=True)
    if getattr(args, "output", None):
        output = Path(args.output).expanduser().resolve()
        _private_dir(output.parent)
        _atomic_json(output, payload)
        print(f"ANALYSIS ARTIFACT {output}", file=sys.stderr)
    print(json.dumps(payload, ensure_ascii=False, indent=2))
    return 0


def _trial_profile(trial: dict[str, Any], observation: dict[str, Any]) -> HarnessProfile | None:
    cfg = trial.get("config") if isinstance(trial.get("config"), dict) else {}
    agent = cfg.get("agent") if isinstance(cfg.get("agent"), dict) else {}
    agent_info = trial.get("agent_info") if isinstance(trial.get("agent_info"), dict) else {}
    ident = agent.get("name") or agent_info.get("name")
    profile = profile_for_agent(str(ident) if ident else None)
    if profile is None and observation.get("harness_profile"):
        profile = harness_profile(str(observation["harness_profile"]))
    return profile


def _fallback_host_trajectory(trial_dir: Path, trial: dict[str, Any], observation: dict[str, Any]) -> dict[str, Any] | None:
    profile = _trial_profile(trial, observation)
    params = _call_rust("fallback_host_trajectory_params", {
        "trial_dir": str(trial_dir), "trial": trial, "observation": observation,
        "profile": profile.to_dict() if profile is not None else None,
    }, sanitize=True)
    if params is None:
        return None
    return host_audit_to_atif(
        params["transcript"], instruction=params["instruction"], system_prompt=params["system_prompt"],
        agent_name=params["agent_name"], agent_version=params["agent_version"], model_name=params["model_name"],
        tool_definitions=[], session_id=params["session_id"],
        credential_boundary=params["credential_boundary"], harness_profile=params["harness_profile"],
    )


def _artifact_id(observation: dict[str, Any]) -> str:
    return str(_call_rust("artifact_id", {"observation": observation}, sanitize=True))


def collect_trajectories(args: argparse.Namespace) -> int:
    output_root = _private_dir(args.output_root)
    manifest_path, summary_path, trials_root = output_root / "manifest.jsonl", output_root / "summary.json", output_root / "trials"
    if manifest_path.exists() or summary_path.exists():
        raise ValueError("trajectory output root already contains a collection")
    if trials_root.exists():
        raise ValueError("trajectory output root already contains trial artifacts")
    trials_root.mkdir(mode=0o700)
    manifest_rows: list[dict[str, Any]] = []
    for observation in _observations(args):
        trial_dir = Path(observation["source"])
        trial = json.loads((trial_dir / "result.json").read_text(encoding="utf-8"))
        artifact_id = _artifact_id(observation)
        artifact_root = trials_root / artifact_id
        artifact_root.mkdir(mode=0o700, exist_ok=False)
        source_trajectory = trial_dir / "agent" / "trajectory.json"
        trajectory_status, trajectory_error, trajectory = "missing", None, None
        if source_trajectory.is_file():
            try:
                loaded = json.loads(source_trajectory.read_text(encoding="utf-8"))
                if not isinstance(loaded, dict):
                    raise ValueError("trajectory root must be a JSON object")
                validate_atif(loaded)
                trajectory, trajectory_status = loaded, "native_atif"
            except (OSError, ValueError, json.JSONDecodeError) as exc:
                trajectory_error, trajectory_status = str(exc), "invalid_atif"
        if trajectory is None:
            fallback = _fallback_host_trajectory(trial_dir, trial, observation)
            if fallback is not None:
                trajectory, trajectory_status, trajectory_error = fallback, "projected_host_audit", None
        collected_path: str | None = None
        if trajectory is not None:
            target = artifact_root / "trajectory.json"
            host_transcript = None
            try:
                lt = json.loads(_host_transcript_path(trial_dir).read_text(encoding="utf-8"))
                if isinstance(lt, list) and all(isinstance(r, dict) for r in lt):
                    host_transcript = lt
            except (OSError, json.JSONDecodeError):
                pass
            write_collected_trajectory(target, trajectory, host_transcript=host_transcript)
            collected_path = str(target.relative_to(output_root))
        attribution_path = artifact_root / "attribution.json"
        records = _call_rust("build_trajectory_records", {
            "observation": observation, "artifact_id": artifact_id, "trajectory_status": trajectory_status,
            "trajectory_error": trajectory_error, "collected_path": collected_path,
            "attribution_rel": str(attribution_path.relative_to(output_root)),
        }, sanitize=True)
        _atomic_json(attribution_path, records["attribution_payload"])
        manifest_rows.append(records["manifest_row"])
    temporary = output_root / ".manifest.jsonl.partial"
    temporary.write_text("".join(json.dumps(r, ensure_ascii=False, sort_keys=True) + "\n" for r in manifest_rows), encoding="utf-8")
    temporary.chmod(0o600)
    os.replace(temporary, manifest_path)
    _atomic_json(summary_path, _call_rust("build_trajectory_summary", {"manifest_rows": manifest_rows, "manifest_name": manifest_path.name}))
    print(summary_path)
    return 0


def score(args: argparse.Namespace) -> int:
    if args.expected_tasks < 1 or args.expected_attempts < 1:
        raise ValueError("expected task and attempt counts must be positive")
    expected_names, expected_checksums = None, {}
    if args.tasks_root:
        expected_task_rows = _load_tasks(args.tasks_root)
        expected_names = sorted({f"terminal-bench/{task.name}" for task in expected_task_rows})
        if len(expected_names) != args.expected_tasks:
            raise ValueError("expected task count does not match the pinned dataset checkout")
        if len(expected_task_rows) == TASK_COUNT:
            expected_checksums = _load_frozen_task_checksums(expected_task_rows)
    expected_args, profile_defaults, expected_ver = _provenance_context(args)
    payload = _call_rust("score", {
        "observations": _observations(args), "expected_tasks": args.expected_tasks,
        "expected_attempts": args.expected_attempts, "task_count": TASK_COUNT,
        "expected_names": expected_names, "expected_checksums": expected_checksums,
        "expected_args": expected_args, "profile_defaults": profile_defaults, "expected_agent_version": expected_ver,
    }, sanitize=True)
    if getattr(args, "output", None):
        output = Path(args.output).expanduser().resolve()
        _private_dir(output.parent)
        _atomic_json(output, payload)
        print(f"SCORE ARTIFACT {output}", file=sys.stderr)
    print(json.dumps(payload, ensure_ascii=False, indent=2))
    return 0


def _build_retry_plan(args: argparse.Namespace) -> dict[str, Any]:
    if args.expected_attempts < 1:
        raise ValueError("expected attempt count must be positive")
    expected_tasks = _load_tasks(args.tasks_root)
    expected_checksums = _load_frozen_task_checksums(expected_tasks) if len(expected_tasks) == TASK_COUNT else {}
    expected_args, profile_defaults, expected_ver = _provenance_context(args)
    return _call_rust("build_retry_plan", {
        "observations": _observations(args), "expected_tasks": [_task_to_dict(t) for t in expected_tasks],
        "expected_attempts": args.expected_attempts, "expected_checksums": expected_checksums,
        "expected_args": expected_args, "profile_defaults": profile_defaults, "expected_agent_version": expected_ver,
    }, sanitize=True)


def plan_retries(args: argparse.Namespace) -> int:
    print(json.dumps(_build_retry_plan(args), ensure_ascii=False, indent=2))
    return 0


def _retry_template(args: argparse.Namespace) -> dict[str, Any]:
    template = _call_rust("load_retry_template", {
        "template": os.path.expanduser(str(args.template)), "expected_model": args.expected_model,
    })
    _private_dir(template["jobs_dir"])
    return template


def write_retry_configs(args: argparse.Namespace) -> int:
    _call_rust("validate_job_prefix", {"job_prefix": args.job_prefix})
    plan = _build_retry_plan(args)
    if plan["surplus_valid_trials"] or plan["unexpected_tasks"]:
        raise ValueError("cannot generate an exact retry series from a ledger with surplus or unexpected valid trials")
    template = _retry_template(args)
    output_root, task_rows = _private_dir(args.output_root), _load_tasks(args.tasks_root)
    jobs_dir = Path(template["jobs_dir"]).expanduser().resolve(strict=True)
    planned = _call_rust("plan_retry_configs", {
        "job_prefix": args.job_prefix, "plan": plan, "template": template,
        "output_root": str(output_root), "jobs_dir": str(jobs_dir),
        "tasks": [_task_to_dict(t) for t in task_rows],
        "profiles": [p.to_dict() for p in harness_profiles()],
        "source_jobs": [str(Path(v).expanduser().resolve(strict=True)) for v in args.jobs],
    })
    manifest, created = Path(planned["manifest_path"]), []
    try:
        for output_str, config in planned["pending"]:
            output_path = Path(output_str)
            _atomic_json(output_path, config)
            created.append(output_path)
        _atomic_json(manifest, planned["manifest_payload"])
    except Exception:
        for output_path in created:
            output_path.unlink(missing_ok=True)
        raise
    print(manifest)
    for config_path in planned["configs"]:
        print(config_path)
    return 0


def run_until_complete(args: argparse.Namespace) -> int:
    if not 1 <= args.max_waves <= 100:
        raise ValueError("max waves must be between 1 and 100")
    jobs = [str(Path(v).expanduser().resolve(strict=True)) for v in args.jobs]
    jobs_dir = Path(_retry_template(args)["jobs_dir"]).expanduser().resolve(strict=True)
    for wave in range(args.max_waves + 1):
        args.jobs = jobs
        plan = _build_retry_plan(args)
        _say(f"AUTOFILL PLAN wave={wave} valid={plan['valid_trials']} missing={plan['missing_valid_trials']}")
        if plan["surplus_valid_trials"] or plan["unexpected_tasks"]:
            raise ValueError("autofill ledger has surplus or unexpected valid trials")
        if plan["complete"]:
            _say(f"AUTOFILL COMPLETE valid={plan['valid_trials']}")
            return 0
        if wave == args.max_waves:
            raise RuntimeError(f"exact coverage still missing after {args.max_waves} waves")
        wave_prefix = f"{args.job_prefix}-w{wave + 1:02d}"
        writer_args = copy.copy(args)
        writer_args.job_prefix = wave_prefix
        write_retry_configs(writer_args)
        manifest = json.loads((Path(args.output_root).expanduser().resolve(strict=True) / f"{wave_prefix}-manifest.json").read_text(encoding="utf-8"))
        configs, job_names = manifest.get("configs"), manifest.get("job_names")
        if not isinstance(configs, list) or not configs:
            raise RuntimeError("incomplete autofill plan emitted no configs")
        if not isinstance(job_names, list) or len(job_names) != len(configs):
            raise RuntimeError("autofill manifest has inconsistent job names")
        exit_code = run_series(argparse.Namespace(harbor=args.harbor, config=configs))
        if exit_code:
            return exit_code
        new_jobs = [jobs_dir / str(name) for name in job_names]
        missing_jobs = [path for path in new_jobs if not path.is_dir()]
        if missing_jobs:
            raise RuntimeError(f"autofill jobs were not created: {missing_jobs}")
        jobs.extend(str(path.resolve(strict=True)) for path in new_jobs)
    return 0


def _add_provenance_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--harness", choices=harness_profile_ids(), default="tofu")
    for flag, typ in (
        ("--expected-agent-name", None), ("--expected-agent-version", None),
        ("--expected-reasoning-effort", None), ("--expected-temperature", float),
        ("--expected-top-p", float), ("--expected-max-rounds", int),
        ("--expected-context-checkpoint-tokens", int), ("--expected-max-output-tokens", int),
        ("--expected-context-window-tokens", int), ("--expected-environment-import-path", None),
        ("--expected-base-disk-sha256", None),
    ):
        parser.add_argument(flag, **({"type": typ} if typ is not None else {}))


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("list-harnesses", help="print harness identity and credential contracts").set_defaults(func=list_harnesses)

    prepare = sub.add_parser("prepare-assets")
    for flag in ("--tasks-root", "--assets-root", "--crane", "--archive-tool"):
        prepare.add_argument(flag, required=True)
    prepare.add_argument("--registry-mirror", action="append", default=[])
    prepare.add_argument("--genisoimage")
    prepare.add_argument("--workers", type=int, choices=range(1, 17))
    prepare.add_argument("--task", action="append")
    prepare.set_defaults(func=prepare_assets)

    cache = sub.add_parser("prepare-cache")
    for flag in ("--tasks-root", "--assets-root", "--cache-root", "--base-disk", "--qemu", "--qemu-img"):
        cache.add_argument(flag, required=True)
    cache.add_argument("--workers", type=int, choices=range(1, 17))
    cache.add_argument("--prepare-timeout-sec", type=float, default=3600.0)
    cache.add_argument("--task", action="append")
    cache.set_defaults(func=prepare_cache)

    config = sub.add_parser("write-config")
    for flag in ("--tasks-root", "--assets-root", "--control-root", "--state-root",
                 "--cache-root", "--jobs-dir", "--base-disk", "--qemu", "--qemu-img", "--job-name"):
        config.add_argument(flag, required=True)
    config.add_argument("--attempts", type=int, default=1)
    config.add_argument("--concurrency", type=int)
    config.add_argument("--agent-concurrency", type=int)
    config.add_argument("--max-retries", type=int, default=2)
    config.add_argument("--egress-max-gib", type=int, default=16)
    config.add_argument("--egress-global-concurrency", type=int, default=16)
    config.add_argument("--model", default="deepseek-v4-flash-yourprovider")
    config.add_argument("--harness", choices=harness_profile_ids(), default="tofu")
    config.add_argument("--allow-guest-credentials", action="store_true")
    config.add_argument("--reasoning-effort", choices=("low", "high", "max"), default="max")
    config.add_argument("--temperature", type=float, default=1.0)
    config.add_argument("--top-p", type=float, default=0.95)
    config.add_argument("--max-rounds", type=int)
    config.add_argument("--max-output-tokens", type=int)
    config.add_argument("--context-checkpoint-tokens", type=int)
    config.add_argument("--dispatch-max-retries", type=int, default=8)
    config.add_argument("--global-dispatch-concurrency", type=int, default=4)
    config.add_argument("--runtime-timeout-multiplier", type=float, default=4.0)
    config.add_argument("--verifier-timeout-multiplier", type=float)
    config.add_argument("--virtual-time-shift", type=int, choices=range(0, 11))
    config.add_argument("--task", action="append")
    config.set_defaults(func=write_config)

    run = sub.add_parser("run")
    run.add_argument("--harbor", required=True)
    run.add_argument("--config", required=True)
    run.set_defaults(func=run_config)

    series = sub.add_parser("run-series")
    series.add_argument("--harbor", required=True)
    series.add_argument("--config", action="append", required=True)
    series.set_defaults(func=run_series)

    scorer = sub.add_parser("score")
    scorer.add_argument("jobs", nargs="+")
    scorer.add_argument("--expected-model", default="deepseek-v4-flash-yourprovider")
    scorer.add_argument("--expected-tasks", type=int, default=TASK_COUNT)
    scorer.add_argument("--expected-attempts", type=int, default=5)
    scorer.add_argument("--tasks-root")
    scorer.add_argument("--output")
    _add_provenance_arguments(scorer)
    scorer.set_defaults(func=score)

    planner = sub.add_parser("plan-retries")
    planner.add_argument("jobs", nargs="+")
    planner.add_argument("--tasks-root", required=True)
    planner.add_argument("--expected-model", default="deepseek-v4-flash-yourprovider")
    planner.add_argument("--expected-attempts", type=int, default=5)
    _add_provenance_arguments(planner)
    planner.set_defaults(func=plan_retries)

    retry_configs = sub.add_parser("write-retry-configs")
    retry_configs.add_argument("jobs", nargs="+")
    for flag in ("--tasks-root", "--template", "--output-root", "--job-prefix"):
        retry_configs.add_argument(flag, required=True)
    retry_configs.add_argument("--expected-model", default="deepseek-v4-flash-yourprovider")
    retry_configs.add_argument("--expected-attempts", type=int, default=5)
    _add_provenance_arguments(retry_configs)
    retry_configs.set_defaults(func=write_retry_configs)

    autofill = sub.add_parser("run-until-complete")
    autofill.add_argument("jobs", nargs="+")
    for flag in ("--harbor", "--tasks-root", "--template", "--output-root", "--job-prefix"):
        autofill.add_argument(flag, required=True)
    autofill.add_argument("--max-waves", type=int, default=20)
    autofill.add_argument("--expected-model", default="deepseek-v4-flash-yourprovider")
    autofill.add_argument("--expected-attempts", type=int, default=5)
    _add_provenance_arguments(autofill)
    autofill.set_defaults(func=run_until_complete)

    analyzer = sub.add_parser("analyze")
    analyzer.add_argument("jobs", nargs="+")
    analyzer.add_argument("--expected-model", default="deepseek-v4-flash-yourprovider")
    analyzer.add_argument("--output")
    analyzer.set_defaults(func=analyze)

    collector = sub.add_parser("collect-trajectories", help="copy privacy-safe ATIF traces and layered failure attributions")
    collector.add_argument("jobs", nargs="+")
    collector.add_argument("--output-root", required=True)
    collector.add_argument("--expected-model", default="deepseek-v4-flash-yourprovider")
    collector.set_defaults(func=collect_trajectories)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return int(args.func(args))
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
