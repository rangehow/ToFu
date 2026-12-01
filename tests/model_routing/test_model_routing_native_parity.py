"""Pure-Rust wire-grant and offering-metadata leaf behavior (single-path, no Python fallback)."""
from __future__ import annotations

import copy

import pytest

from lib.model_routing import offering_metadata, wire_grants
from lib.model_routing.domain import ModelRoutingError

pytestmark = pytest.mark.unit

GRANTS = [
    {"creator_id": "creator", "model_id": "alpha"},
    {
        "creator_id": "creator",
        "model_id": "alpha",
        "excluded_wire_model_ids": ["alpha-1", "alpha-2"],
    },
    {
        "creator_id": "creator",
        "model_id": "beta",
        "excluded_wire_model_ids": [],
    },
    {"creator_id": "other", "model_id": "alpha"},
    {"creator_id": "", "model_id": "gamma"},
]


def test_grant_for_returns_first_matching_row_by_identity():
    cases = [
        ({"creator_id": "creator", "model_id": "alpha"}, GRANTS[0]),
        ({"creator_id": "creator", "model_id": "beta"}, GRANTS[2]),
        ({"creator_id": "creator", "model_id": "missing"}, None),
        ({"creator_id": "", "model_id": "gamma"}, GRANTS[4]),
        ({"model_id": "alpha"}, None),
    ]
    for ref, expected in cases:
        actual = wire_grants.grant_for(GRANTS, ref)
        assert actual == expected
        if expected is not None:
            assert actual is expected


def test_grant_allows_wire_enforces_exclusions():
    assert wire_grants.grant_allows_wire(None, "alpha-1") is False
    assert wire_grants.grant_allows_wire({}, "alpha-1") is True
    assert wire_grants.grant_allows_wire({"excluded_wire_model_ids": None}, "alpha-1") is True
    excluded = {"excluded_wire_model_ids": ["alpha-1"]}
    assert wire_grants.grant_allows_wire(excluded, "alpha-1") is False
    assert wire_grants.grant_allows_wire(excluded, "alpha-2") is True
    mixed = {"excluded_wire_model_ids": ["1", 1, True]}
    assert wire_grants.grant_allows_wire(mixed, "1") is False
    assert wire_grants.grant_allows_wire(mixed, "True") is False
    assert wire_grants.grant_allows_wire(mixed, "") is True


def test_grant_exclusions_by_model_unions_across_credentials():
    credentials = [
        {"credential_id": "c1", "authorization": {"models": GRANTS}},
        {"credential_id": "c2"},
        {"credential_id": "c3", "authorization": None},
        {
            "credential_id": "c4",
            "authorization": {
                "models": [
                    {
                        "creator_id": "creator",
                        "model_id": "alpha",
                        "excluded_wire_model_ids": ["alpha-3", "alpha-1"],
                    },
                    {"creator_id": "creator", "model_id": "beta"},
                ]
            },
        },
    ]
    assert wire_grants.grant_exclusions_by_model(credentials) == {
        ("creator", "alpha"): {"alpha-1", "alpha-2", "alpha-3"},
        ("creator", "beta"): set(),
        ("other", "alpha"): set(),
        ("", "gamma"): set(),
    }


@pytest.mark.parametrize(
    "row,expected",
    [
        ({}, None),
        ({"context_window": 32768}, 32768),
        ({"context_window": 0, "context_length": 16384}, 16384),
        ({"context_window": True, "context_length": 16384}, 16384),
        ({"context_window": "32000", "context_length": None}, None),
        ({"context_window": -1, "context_length": 2}, 2),
        ({"context_window": 2**80}, 2**80),
        ({"context_length": 1}, 1),
    ],
)
def test_declared_context_window_handles_big_ints_and_rejects_bools(row, expected):
    assert offering_metadata.declared_context_window(row) == expected


@pytest.mark.parametrize(
    "offering,expected",
    [
        ({}, []),
        ({"inherited_model_fields": []}, []),
        (
            {"inherited_model_fields": ["context_window", "capabilities"]},
            ["capabilities", "context_window"],
        ),
        ({"inherited_model_fields": ["capabilities"]}, ["capabilities"]),
    ],
)
def test_inherited_model_fields_validates_and_sorts(offering, expected):
    assert offering_metadata.inherited_model_fields(offering) == expected


@pytest.mark.parametrize(
    "offering",
    [
        {"inherited_model_fields": None},
        {"inherited_model_fields": "capabilities"},
        {"inherited_model_fields": ["capabilities", "capabilities"]},
        {"inherited_model_fields": ["pricing"]},
        {"inherited_model_fields": ["capabilities", "context_window", "pricing"]},
        {"inherited_model_fields": [1]},
    ],
)
def test_inherited_model_fields_rejects_invalid_inputs(offering):
    with pytest.raises(ModelRoutingError):
        offering_metadata.inherited_model_fields(offering)


def test_apply_inherited_fields_deep_copies_and_keeps_overrides():
    model = {"capabilities": ["text"], "context_window": 500000}
    offering = {
        "inherited_model_fields": ["context_window", "capabilities"],
        "context_window": 32768,
    }
    before = copy.deepcopy(offering)
    offering_metadata.apply_inherited_model_fields(offering, model)
    assert offering["context_window"] == 500000
    assert offering["capabilities"] == ["text"]
    assert offering["inherited_model_fields"] == ["capabilities", "context_window"]
    offering["capabilities"].append("vision")
    assert model["capabilities"] == ["text"]
    assert before["context_window"] == 32768
