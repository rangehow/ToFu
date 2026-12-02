"""Machine-readable harness registry for rootless benchmark runs."""

from __future__ import annotations

from dataclasses import asdict, dataclass
from typing import Any, Literal

from serverctl_pkg._rust_bridge import call as _rust_call

CredentialBoundary = Literal["host-only", "guest-explicit"]


@dataclass(frozen=True)
class HarnessProfile:
    """Stable configuration and security contract for one agent harness."""

    profile_id: str
    harbor_agent: str
    agent_name: str
    agent_version: str | None
    credential_boundary: CredentialBoundary
    trajectory_format: str
    comparison_target: str | None
    default_max_output_tokens: int | None
    default_context_window_tokens: int | None
    default_max_rounds: int | None
    default_context_checkpoint_tokens: int | None
    host_dispatch: bool
    notes: str

    @property
    def requires_guest_credentials(self) -> bool:
        return self.credential_boundary == "guest-explicit"

    def to_dict(self) -> dict[str, object]:
        payload = asdict(self)
        payload["requires_guest_credentials"] = self.requires_guest_credentials
        return payload


def _from_dict(raw: dict[str, Any]) -> HarnessProfile:
    return HarnessProfile(**raw)


def harness_profile(profile_id: str) -> HarnessProfile:
    """Resolve a stable profile id or fail with the complete allowed set."""
    return _from_dict(_rust_call("rootless_vm_harness_profile", {"profile_id": profile_id}))


def harness_profile_ids() -> tuple[str, ...]:
    return tuple(_rust_call("rootless_vm_harness_profile_ids"))


def harness_profiles() -> tuple[HarnessProfile, ...]:
    return tuple(_from_dict(row) for row in _rust_call("rootless_vm_harness_profiles"))


def profile_for_agent(agent_name_or_import: str | None) -> HarnessProfile | None:
    raw = _rust_call("rootless_vm_profile_for_agent", {"agent": agent_name_or_import})
    return _from_dict(raw) if raw is not None else None
