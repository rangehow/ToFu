"""Pure planning for Codex grant history; not a persistence authority.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from dataclasses import dataclass

from lib.model_routing._rust_bridge import call as _rust_call


@dataclass(frozen=True, order=True)
class ModelIdentity:
    creator_id: str
    model_id: str


@dataclass(frozen=True)
class Observation:
    wire_id: str
    model: ModelIdentity | None
    reservable_pending: bool = False


@dataclass(frozen=True)
class GrantHistory:
    complete: bool
    wires: frozenset[str]
    models: frozenset[ModelIdentity]
    pending_wires: frozenset[str] = frozenset()


@dataclass(frozen=True)
class GrantPlan:
    history: GrantHistory
    grants: frozenset[ModelIdentity]


def _history_payload(history: GrantHistory) -> dict:
    if type(history.complete) is not bool:
        raise ValueError("history completeness must be an explicit boolean")
    return {
        "complete": history.complete,
        "wires": sorted(history.wires),
        "models": [
            {"creator_id": m.creator_id, "model_id": m.model_id}
            for m in sorted(history.models)
        ],
        "pending_wires": sorted(history.pending_wires),
    }


def _history_from_json(raw: dict) -> GrantHistory:
    return GrantHistory(
        complete=bool(raw["complete"]),
        wires=frozenset(raw["wires"]),
        models=frozenset(
            ModelIdentity(m["creator_id"], m["model_id"]) for m in raw["models"]
        ),
        pending_wires=frozenset(raw.get("pending_wires") or ()),
    )


def _observations_payload(observations: tuple[Observation, ...]) -> list[dict]:
    out = []
    for obs in observations:
        if not isinstance(obs.wire_id, str) or not obs.wire_id:
            raise ValueError("wire identity must be nonempty")
        if obs.model is not None and not isinstance(obs.model, ModelIdentity):
            raise ValueError("model identity must be complete")
        if obs.model is not None and (
            not isinstance(obs.model.creator_id, str)
            or not isinstance(obs.model.model_id, str)
        ):
            raise ValueError("model identity must be complete")
        out.append(
            {
                "wire_id": obs.wire_id,
                "model": (
                    None
                    if obs.model is None
                    else {
                        "creator_id": obs.model.creator_id,
                        "model_id": obs.model.model_id,
                    }
                ),
                "reservable_pending": bool(obs.reservable_pending),
            }
        )
    return out


def establish_codex_baseline(
    history: GrantHistory, observations: tuple[Observation, ...]
) -> GrantHistory:
    """Record an owner-authorized baseline without granting any models."""
    res = _rust_call(
        "establish_codex_baseline",
        {
            "history": _history_payload(history),
            "observations": _observations_payload(observations),
        },
    )
    return _history_from_json(res)


def plan_codex_grants(
    history: GrantHistory,
    grants: frozenset[ModelIdentity],
    observations: tuple[Observation, ...],
) -> GrantPlan:
    """Preserve grants and propose grants only for provably novel identities."""
    res = _rust_call(
        "plan_codex_grants",
        {
            "history": _history_payload(history),
            "grants": [[g.creator_id, g.model_id] for g in sorted(grants)],
            "observations": _observations_payload(observations),
        },
    )
    return GrantPlan(
        history=_history_from_json(res["history"]),
        grants=frozenset(ModelIdentity(g[0], g[1]) for g in res["grants"]),
    )
