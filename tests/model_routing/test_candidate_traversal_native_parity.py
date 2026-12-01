"""Pure-Rust candidate traversal, exclusions, health admission, and account rotation."""
from __future__ import annotations

import time

import pytest

from lib.model_routing import ModelRef, NativeModelSelection, ProviderOfferingRef
from lib.model_routing.candidate_compiler import RouteCandidateCompiler, RoutePolicy
from lib.model_routing.health import HealthTarget, RouteHealthRegistry
from tests.model_routing.test_model_routing_contract import _full_document
from tests.support.model_registration import complete_registration

pytestmark = pytest.mark.unit


def _document():
    return complete_registration(_full_document())


def _account_document():
    document = _document()
    document["creators"][0]["creator_id"] = "openai"
    for ref in document["models"] + [row["model"] for row in document["offerings"]]:
        ref["creator_id"] = "openai"
    document["providers"][0]["provider_id"] = "oauth_codex"
    document["provider_accesses"][0]["provider_id"] = "oauth_codex"
    document["credentials"][1]["enabled"] = False
    document["credentials"][1]["authorization"]["models"] = []
    document["connections"][0].update(
        protocol="openai_responses",
        responses_profile="codex",
        base_url="https://chatgpt.com/backend-api/codex",
    )
    credential = document["credentials"][0]
    credential["kind"] = "oauth"
    credential["secret_reference"] = "browser-ref"
    credential["authorization"].update(
        models=[],
        codex_account_grants={
            "a" * 64: [
                {
                    "creator_id": "openai",
                    "model_id": "alpha",
                    "wire_model_id": "alpha-wire-a",
                }
            ],
            "b" * 64: [
                {
                    "creator_id": "openai",
                    "model_id": "alpha",
                    "wire_model_id": "alpha-wire-a",
                }
            ],
        },
    )
    document["subscription_accounts"] = [
        {
            "provider": "codex",
            "account_id": "oa_" + "a" * 32,
            "subject_fingerprint": "a" * 64,
            "expires_at": 9_999_999_999,
            "is_default": True,
            "method": "browser",
            "secret_reference": "oauth_" + "a" * 32,
            "alias": "",
            "credential_id": "",
        },
        {
            "provider": "codex",
            "account_id": "oa_" + "b" * 32,
            "subject_fingerprint": "b" * 64,
            "expires_at": 9_999_999_999,
            "is_default": False,
            "method": "browser",
            "secret_reference": "oauth_" + "b" * 32,
            "alias": "",
            "credential_id": "",
        },
    ]
    return document


SEL_ALPHA = NativeModelSelection(ModelRef("creator", "alpha"), None, "provider-a")
SEL_PROVIDER = NativeModelSelection(
    None, ProviderOfferingRef("provider-a", "alpha-a"), "provider-a"
)


@pytest.mark.parametrize(
    "selection",
    [
        SEL_ALPHA,
        SEL_PROVIDER,
        NativeModelSelection(ModelRef("creator", "beta"), None, ""),
    ],
)
@pytest.mark.parametrize(
    "policy",
    [
        RoutePolicy(),
        RoutePolicy(required_capabilities=frozenset({"text"}), required_context=150_000),
        RoutePolicy(required_protocols=frozenset({"openai"})),
        RoutePolicy(cache_affinity_connection_id="connection-a"),
        RoutePolicy(max_input_price=1.0, max_output_price=2.0, price_currency="USD"),
    ],
)
def test_rust_traversal_returns_stable_ranked_candidates(selection, policy):
    compiler = RouteCandidateCompiler(_document())
    rejections: dict[str, int] = {}
    candidates = compiler.compile(selection, policy=policy, rejections=rejections)
    assert candidates == sorted(candidates, key=lambda c: c.score)
    if policy.cache_affinity_connection_id and candidates:
        aff = [
            c
            for c in candidates
            if c.connection["connection_id"] == policy.cache_affinity_connection_id
        ]
        for cand in aff:
            assert "cache_affinity" in cand.selection_reasons


@pytest.mark.parametrize(
    "kind,expected_reason",
    [
        ("deployment", "deployment_excluded"),
        ("connection", "connection_excluded"),
        ("credential", "credential_excluded"),
    ],
)
def test_exclusions_and_witness_are_enforced(kind, expected_reason):
    doc = _document()
    dep_a = next(
        d["deployment_id"]
        for d in doc["deployments"]
        if d["offering_id"] == "alpha-a"
    )
    exclusions = {
        "deployment": {"excluded_deployment_ids": [dep_a]},
        "connection": {"excluded_connection_ids": ["connection-a"]},
        "credential": {"excluded_credential_ids": ["credential-a"]},
    }[kind]
    compiler = RouteCandidateCompiler(doc)
    rejections: dict[str, int] = {}
    candidates = compiler.compile(SEL_ALPHA, rejections=rejections, **exclusions)
    assert rejections.get(expected_reason, 0) >= 1
    assert [c.provider_id for c in candidates] == ["provider-b"]
    witnesses = compiler.compile_deployments(SEL_ALPHA)
    assert len(witnesses) == 2


def test_health_admission_excludes_cooling_targets():
    doc = _document()
    dep_a = next(
        d["deployment_id"]
        for d in doc["deployments"]
        if d["offering_id"] == "alpha-a"
    )
    health = RouteHealthRegistry(clock=lambda: 100.0)
    health.record_failure(
        HealthTarget("deployment", dep_a), reason="timeout", cooldown_seconds=60
    )
    health.record_failure(
        HealthTarget("credential", "credential-b"), reason="rejected", cooldown_seconds=60
    )
    rejections: dict[str, int] = {}
    candidates = RouteCandidateCompiler(doc).compile(
        SEL_ALPHA, health=health, rejections=rejections
    )
    assert candidates == []
    assert rejections.get("health_unavailable") == 2


def test_account_quota_and_rotation_order_and_rejections():
    document = _account_document()
    selection = NativeModelSelection(
        None, ProviderOfferingRef("oauth_codex", "alpha-a"), "oauth_codex"
    )
    quota = {
        "oa_" + "b" * 32: {
            "captured_at": time.time() + 1000,
            "primary": {"window_minutes": 60, "used_percent": 100},
        }
    }
    rejections: dict[str, int] = {}
    candidates = RouteCandidateCompiler(document).compile(
        selection, account_quota=quota, rejections=rejections
    )
    assert [c.subscription_account_id for c in candidates] == ["oa_" + "a" * 32]
    assert rejections.get("account_quota_exhausted") == 1


def test_health_rejection_and_quota_rejection_are_counted():
    document = _account_document()
    selection = NativeModelSelection(
        None, ProviderOfferingRef("oauth_codex", "alpha-a"), "oauth_codex"
    )
    health = RouteHealthRegistry(clock=lambda: 100.0)
    health.record_failure(
        HealthTarget("subscription_account", "oa_" + "a" * 32, "oauth_codex"),
        reason="quota",
        cooldown_seconds=60,
    )
    rejections: dict[str, int] = {}
    candidates = RouteCandidateCompiler(document).compile(
        selection, health=health, rejections=rejections
    )
    assert [c.subscription_account_id for c in candidates] == ["oa_" + "b" * 32]
    assert rejections.get("health_unavailable") == 1
