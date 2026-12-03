"""Authorization-diff semantics shared by access-matrix UI and daily probe automation.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

__all__ = [
    "ProposedAuthorization", "apply_proposed_authorizations", "build_cell_states",
    "derive_cell_state", "derive_proposed_authorizations", "project_count",
]


@dataclass
class ProposedAuthorization:
    credential_id: str
    models: list[dict[str, Any]] = field(default_factory=list)
    changed: bool = False


def derive_cell_state(
    *, credential: Mapping[str, Any], wire_model_id: str,
    model_ref: Mapping[str, Any], evidence: Mapping[str, Any] | None,
) -> dict[str, Any]:
    return dict(_rust_call("derive_cell_state", {
        "credential": dict(credential), "wire_model_id": wire_model_id,
        "model_ref": dict(model_ref), "evidence": None if evidence is None else dict(evidence),
    }))


def build_cell_states(
    *, credentials: Sequence[Mapping[str, Any]],
    deployments_by_model: Mapping[tuple[str, str], Sequence[Mapping[str, Any]]],
    evidence_by_wire: Mapping[str, Mapping[str, Any]],
) -> list[dict[str, Any]]:
    return list(_rust_call("build_cell_states", {
        "credentials": [dict(c) for c in credentials],
        "deployments_by_model": [[k[0], k[1], [dict(d) for d in deps]] for k, deps in deployments_by_model.items()],
        "evidence_by_wire": {str(k): dict(v) for k, v in evidence_by_wire.items()},
    }))


def derive_proposed_authorizations(
    *, cells: Sequence[Mapping[str, Any]],
    current_grants_by_credential: Mapping[str, Sequence[Mapping[str, Any]]],
) -> dict[str, ProposedAuthorization]:
    rows = _rust_call("derive_proposed_authorizations", {
        "cells": [dict(c) for c in cells],
        "current_grants_by_credential": {str(cid): [dict(g) for g in gs] for cid, gs in current_grants_by_credential.items()},
    })
    return {r["credential_id"]: ProposedAuthorization(r["credential_id"], r["models"], bool(r["changed"])) for r in rows}


def project_count(proposals: Mapping[str, ProposedAuthorization]) -> int:
    """Number of credentials whose authorization.models would change."""
    return sum(1 for p in proposals.values() if p.changed)


def apply_proposed_authorizations(
    *, credentials: Sequence[Mapping[str, Any]], proposals: Mapping[str, ProposedAuthorization],
) -> list[dict[str, Any]]:
    return list(_rust_call("apply_proposed_authorizations", {
        "credentials": [dict(c) for c in credentials],
        "proposals": {str(cid): {"credential_id": p.credential_id, "models": p.models, "changed": p.changed} for cid, p in proposals.items()},
    }))
