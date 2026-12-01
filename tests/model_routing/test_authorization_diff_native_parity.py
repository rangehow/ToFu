"""Pure-Rust authorization-diff cell derivation and proposed authorization fold."""
from __future__ import annotations

import pytest

from lib.model_routing import authorization_diff as diff

pytestmark = pytest.mark.unit

MODEL_REF = {"creator_id": "creator", "model_id": "alpha"}


def _credential(excluded=()):
    return {
        "credential_id": "cred",
        "authorization": {
            "models": [
                {
                    "creator_id": "creator",
                    "model_id": "alpha",
                    "excluded_wire_model_ids": list(excluded),
                },
                {"creator_id": "other", "model_id": "alpha"},
            ]
        },
    }


@pytest.mark.parametrize("wire", ["alpha-1", "alpha-2", ""])
@pytest.mark.parametrize(
    "evidence,expected_probe",
    [
        (None, "unprobed"),
        ({}, "unprobed"),
        ({"state": "ok"}, "ok"),
        ({"state": "stale-ok"}, "stale-ok"),
        ({"state": "recommend-disable"}, "recommend-disable"),
        ({"state": "confirmed-disabled"}, "recommend-disable"),
        ({"state": "unknown"}, "pending"),
        ({"state": None}, "pending"),
    ],
)
@pytest.mark.parametrize("excluded", [(), ("alpha-1",)])
def test_derive_cell_state_invariants(wire, evidence, expected_probe, excluded):
    credential = _credential(excluded)
    cell = diff.derive_cell_state(
        credential=credential,
        wire_model_id=wire,
        model_ref=MODEL_REF,
        evidence=evidence,
    )
    expected_enabled = wire not in excluded
    assert list(cell) == [
        "credential_id",
        "wire_model_id",
        "model_ref",
        "probe",
        "enabled",
        "recommend_disable",
        "recommend_enable",
    ]
    assert cell["credential_id"] == "cred"
    assert cell["wire_model_id"] == wire
    assert cell["model_ref"] == MODEL_REF
    assert cell["model_ref"] is not MODEL_REF
    assert cell["probe"] == expected_probe
    assert cell["enabled"] is expected_enabled
    assert cell["recommend_disable"] is (expected_probe == "recommend-disable")
    assert cell["recommend_enable"] is (
        expected_probe == "ok" and not expected_enabled
    )


def test_derive_without_a_grant_or_credential_id():
    credential = {"authorization": None}
    c1 = diff.derive_cell_state(
        credential=credential,
        wire_model_id="alpha-1",
        model_ref=MODEL_REF,
        evidence=None,
    )
    assert c1["credential_id"] is None
    assert c1["enabled"] is False
    assert c1["probe"] == "unprobed"
    assert c1["recommend_enable"] is False

    c2 = diff.derive_cell_state(
        credential=credential,
        wire_model_id="alpha-1",
        model_ref=MODEL_REF,
        evidence={"state": "ok"},
    )
    assert c2["enabled"] is False
    assert c2["probe"] == "ok"
    assert c2["recommend_enable"] is True


def test_build_cell_states_skips_empty_wires_and_preserves_order():
    credentials = [
        _credential(),
        {"credential_id": "cred-2", "authorization": {"models": []}},
        {"credential_id": "cred-3"},
    ]
    deployments = {
        ("creator", "alpha"): [
            {"wire_model_id": "alpha-1"},
            {"wire_model_id": ""},
            {"wire_model_id": "alpha-2"},
        ],
        ("other", "beta"): [{"wire_model_id": "beta-1"}],
    }
    evidence = {
        "alpha-1": {"state": "ok"},
        "alpha-2": {"state": "recommend-disable"},
        "beta-1": {"state": "stale-ok"},
    }
    cells = diff.build_cell_states(
        credentials=credentials,
        deployments_by_model=deployments,
        evidence_by_wire=evidence,
    )
    assert [cell["wire_model_id"] for cell in cells] == (
        ["alpha-1", "alpha-2", "beta-1"] * 3
    )
    assert [cell["enabled"] for cell in cells[:3]] == [True, True, False]
    assert [cell["enabled"] for cell in cells[3:6]] == [False, False, False]


def test_proposed_authorization_fold_and_apply():
    credentials = [_credential(("alpha-2",))]
    deployments = {
        ("creator", "alpha"): [
            {"wire_model_id": "alpha-1"},
            {"wire_model_id": "alpha-2"},
        ]
    }
    cells = diff.build_cell_states(
        credentials=credentials,
        deployments_by_model=deployments,
        evidence_by_wire={"alpha-2": {"state": "ok"}},
    )
    proposals = diff.derive_proposed_authorizations(
        cells=cells,
        current_grants_by_credential={
            "cred": credentials[0]["authorization"]["models"]
        },
    )
    assert proposals["cred"].changed is True
    assert proposals["cred"].models == [
        {"creator_id": "creator", "model_id": "alpha"},
        {"creator_id": "other", "model_id": "alpha"},
    ]
    assert diff.project_count(proposals) == 1
    updated = diff.apply_proposed_authorizations(
        credentials=credentials, proposals=proposals
    )
    assert updated[0]["authorization"]["models"] == proposals["cred"].models
