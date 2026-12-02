"""ATIF trajectory production and privacy-safe collection helpers."""

from __future__ import annotations

from pathlib import Path
from typing import Any

from serverctl_pkg._rust_bridge import call as _rust_call


def host_audit_to_atif(
    transcript: list[dict[str, Any]], *, instruction: str, system_prompt: str,
    agent_name: str, agent_version: str, model_name: str, tool_definitions: list[dict[str, Any]],
    session_id: str | None, credential_boundary: str = "host-only", harness_profile: str | None = None,
) -> dict[str, Any]:
    return dict(
        _rust_call(
            "rootless_vm_trajectory_host_audit_to_atif",
            {
                "transcript": transcript, "instruction": instruction, "system_prompt": system_prompt,
                "agent_name": agent_name, "agent_version": agent_version, "model_name": model_name,
                "tool_definitions": tool_definitions, "session_id": session_id,
                "credential_boundary": credential_boundary, "harness_profile": harness_profile,
            },
            sanitize=True,
        )
    )


def persist_host_atif(logs_dir: Path, **kwargs: Any) -> Path:
    return Path(_rust_call("rootless_vm_trajectory_persist_host_atif", {"logs_dir": str(logs_dir), **kwargs}, sanitize=True)["path"])


def _redact_text(value: str) -> str:
    return str(_rust_call("rootless_vm_trajectory_redact_text", {"value": value, "answer_mode": False}))


def _redact_answer_text(value: str) -> str:
    return str(_rust_call("rootless_vm_trajectory_redact_text", {"value": value, "answer_mode": True}))


def sanitize_collected_trajectory(payload: dict[str, Any]) -> dict[str, Any]:
    return dict(_rust_call("rootless_vm_trajectory_sanitize", {"payload": payload}, sanitize=True))


def validate_atif(payload: dict[str, Any]) -> None:
    _rust_call("rootless_vm_trajectory_validate", {"payload": payload}, sanitize=True)


def _normalize_usage_from_host_audit(payload: dict[str, Any], host_transcript: list[dict[str, Any]]) -> dict[str, Any]:
    return dict(_rust_call("rootless_vm_trajectory_normalize_usage", {"payload": payload, "host_transcript": host_transcript}, sanitize=True))


def write_collected_trajectory(path: Path, payload: dict[str, Any], *, host_transcript: list[dict[str, Any]] | None = None) -> None:
    _rust_call("rootless_vm_trajectory_write_collected", {"path": str(path), "payload": payload, "host_transcript": host_transcript}, sanitize=True)
