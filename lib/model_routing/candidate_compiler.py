"""Request-local route eligibility, credential grants and stable ranking.

Single-path pure-Rust authority via ``_rust_bridge`` stateful compiler handles.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
import time
from typing import Any
import weakref

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import daemon_generation as _daemon_generation
from lib.model_routing._rust_bridge import queue_drop as _queue_drop

from .domain import (
    ModelRef,
    NativeModelSelection,
    _extra_thinking_formats,
)
from .health import RouteHealthRegistry


@dataclass(frozen=True, slots=True)
class RoutePolicy:
    required_capabilities: frozenset[str] = frozenset({"text"})
    required_context: int = 1
    required_protocols: frozenset[str] = frozenset()
    max_input_price: float | None = None
    max_output_price: float | None = None
    price_currency: str = "USD"
    cache_affinity_connection_id: str = ""
    location_reachability: Any = None


@dataclass(frozen=True, slots=True)
class RouteCandidate:
    model: dict[str, Any] | None
    provider: dict[str, Any]
    provider_access: dict[str, Any]
    offering: dict[str, Any]
    deployment: dict[str, Any]
    connection: dict[str, Any]
    credential: dict[str, Any]
    score: tuple[Any, ...]
    selection_reasons: tuple[str, ...] = ()
    codex_account_fingerprints: tuple[str, ...] = ()
    subscription_account_id: str = ""

    @property
    def dispatch_capabilities(self) -> set[str]:
        capabilities = set(self.offering["capabilities"])
        if self.codex_account_fingerprints:
            from .operations import OPENAI_OPERATION_PROTOCOLS, protocols_for_capability

            capabilities = {
                cap
                for cap in capabilities
                if protocols_for_capability(cap) != OPENAI_OPERATION_PROTOCOLS
            }
        return capabilities

    @property
    def provider_id(self) -> str:
        return str(self.provider["provider_id"])


def _candidate_from_spec(spec: Mapping[str, Any]) -> RouteCandidate:
    return RouteCandidate(
        model=spec["model"],
        provider=spec["provider"],
        provider_access=spec["provider_access"],
        offering=spec["offering"],
        deployment=spec["deployment"],
        connection=spec["connection"],
        credential=spec["credential"],
        score=tuple(spec["score"]),
        selection_reasons=tuple(spec["selection_reasons"]),
        codex_account_fingerprints=tuple(spec["codex_account_fingerprints"]),
        subscription_account_id=str(spec.get("subscription_account_id") or ""),
    )


def _selection_payload(selection: NativeModelSelection) -> dict[str, Any]:
    return {
        "model": (
            selection.model.public_dict() if selection.model is not None else None
        ),
        "provider_offering": (
            selection.provider_offering.public_dict()
            if selection.provider_offering is not None
            else None
        ),
        "preferred_provider_id": selection.preferred_provider_id or "",
    }


def _drop_compiler_handle(handle: int, gen: int) -> None:
    _queue_drop("compiler_drop", handle, gen)


def _account_quota_rank(
    snapshot: Mapping[str, Any] | None, now: float
) -> tuple[bool, int]:
    res = _rust_call(
        "account_quota_rank",
        {
            "snapshot": dict(snapshot) if isinstance(snapshot, Mapping) else None,
            "now": float(now),
        },
    )
    return (bool(res[0]), int(res[1]))


def _pricing_allowed(offering: Mapping[str, Any], policy: RoutePolicy) -> bool:
    return bool(
        _rust_call(
            "pricing_allowed",
            {
                "offering": dict(offering) if isinstance(offering, Mapping) else offering,
                "max_input_price": policy.max_input_price,
                "max_output_price": policy.max_output_price,
                "price_currency": policy.price_currency,
            },
        )
    )


def _eligible_accounts(
    idx: Mapping[str, Any], account_fingerprints: tuple[str, ...]
) -> list[tuple[str, bool]]:
    rows = idx["document"].get("subscription_accounts", ())
    res = _rust_call(
        "eligible_accounts",
        {
            "rows": list(rows),
            "fingerprints": list(account_fingerprints),
            "now": float(time.time()),
        },
    )
    return [(str(aid), bool(is_def)) for aid, is_def in res]


def _credential_authorization(
    credential: Mapping[str, Any],
    *,
    connection_id: str,
    model_ref: ModelRef | None,
    wire_model_id: str,
    revoked_grants: Mapping,
) -> tuple[str | None, tuple[str, ...]]:
    revoked_payload = [
        [list(k), v] for k, v in (revoked_grants or {}).items()
    ]
    res = _rust_call(
        "credential_authorization",
        {
            "credential": dict(credential),
            "connection_id": str(connection_id),
            "model_ref": (
                None
                if model_ref is None
                else [model_ref.creator_id, model_ref.model_id]
            ),
            "wire_model_id": str(wire_model_id),
            "revoked_grants": revoked_payload,
        },
    )
    return (res[0], tuple(res[1]))


_CREDENTIAL_AUTHORIZATION_ORACLE = _credential_authorization


class RouteCandidateCompiler:
    """Request-scoped compiler that validates/indexes one authority once in Rust."""

    def __init__(
        self, document: Mapping[str, Any], *, normalized: bool = False
    ) -> None:
        if normalized:
            canonical = document
        else:
            from . import selection_resolution

            canonical = selection_resolution.normalize_document(document)
        self._canonical = canonical
        self._models = {
            (row["creator_id"], row["model_id"]): row
            for row in canonical.get("models", ())
        }
        self._providers = {
            row["provider_id"]: row for row in canonical.get("providers", ())
        }
        self._accesses = {
            row["provider_access_id"]: row
            for row in canonical.get("provider_accesses", ())
        }
        self._offerings = {
            row["offering_id"]: row for row in canonical.get("offerings", ())
        }
        self._deployments = {
            row["deployment_id"]: row for row in canonical.get("deployments", ())
        }
        self._connections = {
            row["connection_id"]: row for row in canonical.get("connections", ())
        }
        self._credentials = {
            row["credential_id"]: row for row in canonical.get("credentials", ())
        }
        self._finalizer: weakref.finalize | None = None
        self._handle: int = 0
        self._gen: int = -1
        self._located_connections: list[dict[str, Any]] = []
        self._create_handle()

    def _create_handle(self) -> None:
        res = _rust_call(
            "compiler_create",
            {"document": self._canonical, "normalized": True},
        )
        if self._finalizer is not None:
            self._finalizer.detach()
        self._handle = int(res["handle"])
        self._gen = _daemon_generation()
        self._located_connections = list(res.get("located_connections") or ())
        self._finalizer = weakref.finalize(
            self, _drop_compiler_handle, self._handle, self._gen
        )

    def _hydrate(self, spec: Mapping[str, Any]) -> RouteCandidate:
        mkey = spec.get("model_key")
        return RouteCandidate(
            model=self._models[(mkey[0], mkey[1])] if mkey is not None else None,
            provider=self._providers[spec["provider_id"]],
            provider_access=self._accesses[spec["provider_access_id"]],
            offering=self._offerings[spec["offering_id"]],
            deployment=self._deployments[spec["deployment_id"]],
            connection=self._connections[spec["connection_id"]],
            credential=self._credentials[spec["credential_id"]],
            score=tuple(spec["score"]),
            selection_reasons=tuple(spec["selection_reasons"]),
            codex_account_fingerprints=tuple(spec["codex_account_fingerprints"]),
            subscription_account_id=str(spec.get("subscription_account_id") or ""),
        )

    def _ensure_handle(self) -> int:
        if _daemon_generation() != self._gen or not self._handle:
            self._create_handle()
        return self._handle

    def resolve_model_id(self, model_id: str) -> ModelRef:
        """Resolve one exact logical ID using this request's validated authority."""
        res = _rust_call(
            "compiler_resolve_model_id",
            {"handle": self._ensure_handle(), "model_id": str(model_id)},
        )
        return ModelRef(res["creator_id"], res["model_id"])

    def _apply_location_reachability(
        self,
        policy: RoutePolicy,
        excluded_connection_ids: Sequence[str],
        rejections: dict[str, int] | None,
    ) -> list[str]:
        effective = list(excluded_connection_ids)
        if callable(policy.location_reachability):
            excluded_set = set(effective)
            for conn in self._located_connections:
                conn_id = conn["connection_id"]
                if conn_id in excluded_set:
                    continue
                verdict = policy.location_reachability(conn)
                reachable = verdict[0] if isinstance(verdict, tuple) else bool(verdict)
                if not reachable:
                    effective.append(conn_id)
                    excluded_set.add(conn_id)
                    if rejections is not None:
                        rejections["remote_model_service_unreachable"] = (
                            rejections.get("remote_model_service_unreachable", 0) + 1
                        )
        return effective

    def _compile_inner(
        self,
        selection: NativeModelSelection,
        *,
        policy: RoutePolicy | None = None,
        health: RouteHealthRegistry | None = None,
        excluded_deployment_ids: Sequence[str] = (),
        excluded_connection_ids: Sequence[str] = (),
        excluded_credential_ids: Sequence[str] = (),
        rejections: dict[str, int] | None = None,
        one_authorization_witness: bool = False,
        max_candidates: int | None = None,
        account_quota: Mapping[str, Mapping[str, Any]] | None = None,
    ) -> list[RouteCandidate]:
        policy = policy or RoutePolicy()
        effective_excluded_conns = self._apply_location_reachability(
            policy, excluded_connection_ids, rejections
        )
        instrumented = _credential_authorization is not _CREDENTIAL_AUTHORIZATION_ORACLE
        payload: dict[str, Any] = {
            "handle": self._ensure_handle(),
            "selection": _selection_payload(selection),
            "required_capabilities": sorted(policy.required_capabilities),
            "required_context": policy.required_context,
            "required_protocols": sorted(policy.required_protocols),
            "max_input_price": policy.max_input_price,
            "max_output_price": policy.max_output_price,
            "price_currency": policy.price_currency,
            "cache_affinity_connection_id": policy.cache_affinity_connection_id,
            "excluded_deployment_ids": list(excluded_deployment_ids),
            "excluded_connection_ids": effective_excluded_conns,
            "excluded_credential_ids": list(excluded_credential_ids),
            "one_authorization_witness": bool(one_authorization_witness),
            "max_candidates": max_candidates,
            "account_quota": (
                {str(k): dict(v) for k, v in account_quota.items()}
                if account_quota
                else {}
            ),
            "now": float(time.time()),
            "track_credential_checks": instrumented,
            "compact": True,
        }
        if health is not None:
            payload["health_handle"] = health._ensure_handle()
            payload["health_now"] = float(health._clock())
        res = _rust_call("compiler_compile", payload)
        if rejections is not None:
            for reason, count in (res.get("rejections") or {}).items():
                rejections[reason] = rejections.get(reason, 0) + int(count)
        if instrumented:
            for check in res.get("credential_checks") or ():
                raw_ref = check.get("model_ref")
                mref = (
                    ModelRef(raw_ref[0], raw_ref[1])
                    if isinstance(raw_ref, list) and len(raw_ref) == 2
                    else None
                )
                _credential_authorization(
                    check["credential"],
                    connection_id=check["connection_id"],
                    model_ref=mref,
                    wire_model_id=check["wire_model_id"],
                    revoked_grants={},
                )
        return [self._hydrate(spec) for spec in res["candidates"]]

    def compile_deployments(
        self,
        selection: NativeModelSelection,
        *,
        policy: RoutePolicy | None = None,
    ) -> list[RouteCandidate]:
        """Secret-free eligibility projection, one authorization witness per deployment."""
        return self._compile_inner(
            selection, policy=policy, one_authorization_witness=True
        )

    def compile(
        self,
        selection: NativeModelSelection,
        *,
        policy: RoutePolicy | None = None,
        health: RouteHealthRegistry | None = None,
        excluded_deployment_ids: Sequence[str] = (),
        excluded_connection_ids: Sequence[str] = (),
        excluded_credential_ids: Sequence[str] = (),
        rejections: dict[str, int] | None = None,
        max_candidates: int | None = None,
        account_quota: Mapping[str, Mapping[str, Any]] | None = None,
    ) -> list[RouteCandidate]:
        return self._compile_inner(
            selection,
            policy=policy,
            health=health,
            excluded_deployment_ids=excluded_deployment_ids,
            excluded_connection_ids=excluded_connection_ids,
            excluded_credential_ids=excluded_credential_ids,
            rejections=rejections,
            max_candidates=max_candidates,
            account_quota=account_quota,
        )

    def compile_fallbacks(
        self,
        failed_selection: NativeModelSelection,
        *,
        policy: RoutePolicy | None = None,
        health: RouteHealthRegistry | None = None,
        original_provider_id: str = "",
        excluded_models: Sequence[ModelRef] = (),
        max_candidates: int | None = None,
        account_quota: Mapping[str, Mapping[str, Any]] | None = None,
    ) -> list[RouteCandidate]:
        """Choose quality-ranked model degradation after one model fully fails."""
        policy = policy or RoutePolicy()
        effective_excluded_conns = self._apply_location_reachability(policy, (), None)
        payload: dict[str, Any] = {
            "handle": self._ensure_handle(),
            "failed_selection": _selection_payload(failed_selection),
            "original_provider_id": str(original_provider_id or ""),
            "excluded_models": [ref.public_dict() for ref in excluded_models],
            "required_capabilities": sorted(policy.required_capabilities),
            "required_context": policy.required_context,
            "required_protocols": sorted(policy.required_protocols),
            "max_input_price": policy.max_input_price,
            "max_output_price": policy.max_output_price,
            "price_currency": policy.price_currency,
            "cache_affinity_connection_id": policy.cache_affinity_connection_id,
            "excluded_connection_ids": effective_excluded_conns,
            "max_candidates": max_candidates,
            "account_quota": (
                {str(k): dict(v) for k, v in account_quota.items()}
                if account_quota
                else {}
            ),
            "now": float(time.time()),
            "compact": True,
        }
        if health is not None:
            payload["health_handle"] = health._ensure_handle()
            payload["health_now"] = float(health._clock())
        specs = _rust_call("compiler_compile_fallbacks", payload)
        return [self._hydrate(spec) for spec in specs]


def compile_candidates(
    document: Mapping[str, Any],
    selection: NativeModelSelection,
    *,
    policy: RoutePolicy | None = None,
    health: RouteHealthRegistry | None = None,
    excluded_deployment_ids: Sequence[str] = (),
    excluded_connection_ids: Sequence[str] = (),
    excluded_credential_ids: Sequence[str] = (),
    rejections: dict[str, int] | None = None,
    max_candidates: int | None = None,
    account_quota: Mapping[str, Mapping[str, Any]] | None = None,
) -> list[RouteCandidate]:
    """Compile bounded runtime candidates; no configured Route entity exists."""
    return RouteCandidateCompiler(document).compile(
        selection,
        policy=policy,
        health=health,
        excluded_deployment_ids=excluded_deployment_ids,
        excluded_connection_ids=excluded_connection_ids,
        excluded_credential_ids=excluded_credential_ids,
        rejections=rejections,
        max_candidates=max_candidates,
        account_quota=account_quota,
    )


def compile_model_fallback_candidates(
    document: Mapping[str, Any],
    failed_selection: NativeModelSelection,
    *,
    policy: RoutePolicy | None = None,
    health: RouteHealthRegistry | None = None,
    original_provider_id: str = "",
    excluded_models: Sequence[ModelRef] = (),
    max_candidates: int | None = None,
    account_quota: Mapping[str, Mapping[str, Any]] | None = None,
) -> list[RouteCandidate]:
    """Choose quality-ranked model degradation after one model fully fails."""
    return RouteCandidateCompiler(document).compile_fallbacks(
        failed_selection,
        policy=policy,
        health=health,
        original_provider_id=original_provider_id,
        excluded_models=excluded_models,
        max_candidates=max_candidates,
        account_quota=account_quota,
    )
