"""Pure-Rust candidate eligibility helpers (quota rank, pricing policy, eligible accounts)."""
from __future__ import annotations

import pytest

from lib.model_routing import candidate_compiler as compiler
from lib.model_routing.candidate_compiler import RoutePolicy

pytestmark = pytest.mark.unit


@pytest.mark.parametrize(
    "snapshot,now,expected",
    [
        (None, 1000.0, (False, 0)),
        ({}, 1000.0, (False, 0)),
        ({"captured_at": 1000}, 1000.0, (False, 0)),
        ({"captured_at": 1000, "primary": {"used_percent": 89.9}}, 1000.0, (False, 0)),
        ({"captured_at": 1000, "primary": {"used_percent": 90}}, 1000.0, (False, 1)),
        ({"captured_at": 1000, "primary": {"used_percent": 100}}, 1000.0, (True, 2)),
        ({"captured_at": 1000, "primary": {"used_percent": "95"}}, 1000.0, (False, 1)),
        ({"captured_at": 1000, "primary": {"used_percent": None}}, 1000.0, (False, 0)),
        (
            {"captured_at": 1000, "primary": {"resets_at": 900, "used_percent": 100}},
            1000.0,
            (False, 0),
        ),
        (
            {"captured_at": 1000, "primary": {"resets_at": 1100, "used_percent": 100}},
            1000.0,
            (True, 2),
        ),
        (
            {
                "captured_at": 1000,
                "window_minutes": 60,
                "primary": {"window_minutes": 1, "used_percent": 100},
            },
            1001.0,
            (True, 2),
        ),
        (
            {
                "captured_at": 1000,
                "window_minutes": 60,
                "primary": {"window_minutes": 1, "used_percent": 100},
            },
            5000.0,
            (False, 0),
        ),
        (
            {"captured_at": 1000, "primary": {"used_percent": 100}},
            1000.0 + 6 * 3600 + 1,
            (False, 0),
        ),
        (
            {"captured_at": 1000, "secondary": {"window_minutes": 60, "used_percent": 92}},
            1001.0,
            (False, 1),
        ),
        (
            {
                "captured_at": 1000,
                "windows": [
                    {"window_minutes": 60, "used_percent": 10},
                    {"window_minutes": 60, "used_percent": 100},
                ],
            },
            1001.0,
            (True, 2),
        ),
        (
            {"captured_at": 1000, "windows": "not-a-list", "primary": {"used_percent": 50}},
            1000.0,
            (False, 0),
        ),
    ],
)
def test_account_quota_rank_bounds_and_staleness(snapshot, now, expected):
    assert compiler._account_quota_rank(snapshot, now) == expected


@pytest.mark.parametrize(
    "offering,max_input,max_output,currency,expected",
    [
        ({}, None, None, "USD", True),
        ({}, 1.0, None, "USD", False),
        ({"actual_pricing": None}, 1.0, None, "USD", False),
        ({"actual_pricing": "not-a-mapping"}, 1.0, None, "USD", False),
        ({"actual_pricing": {}}, 1.0, None, "USD", True),
        ({"actual_pricing": {"currency": "USD"}}, 1.0, None, "USD", True),
        ({"actual_pricing": {"currency": "EUR", "input": 1, "output": 2}}, 1.0, 2.0, "USD", False),
        ({"actual_pricing": {"currency": "EUR", "input": 1, "output": 2}}, 1.0, 2.0, "EUR", True),
        ({"actual_pricing": {"currency": "usd", "input": "1.5", "output": 2}}, 2.0, 2.0, "USD", True),
        ({"actual_pricing": {"currency": "usd", "input": "1.5", "output": 2}}, 1.0, 2.0, "USD", False),
        ({"actual_pricing": {"currency": "USD", "input": 2, "output": 2}}, 3.0, 3.0, "USD", True),
    ],
)
def test_pricing_allowed_policy_rules(offering, max_input, max_output, currency, expected):
    policy = RoutePolicy(
        max_input_price=max_input,
        max_output_price=max_output,
        price_currency=currency,
    )
    assert compiler._pricing_allowed(offering, policy) is expected


def test_eligible_accounts_filters_expiry_and_orders_default_first(monkeypatch):
    monkeypatch.setattr(compiler.time, "time", lambda: 1000.0)
    idx = {
        "document": {
            "subscription_accounts": [
                {
                    "account_id": "b",
                    "provider": "codex",
                    "is_default": False,
                    "subject_fingerprint": "fp",
                    "expires_at": "2000",
                },
                {
                    "account_id": "default",
                    "provider": "codex",
                    "is_default": True,
                    "subject_fingerprint": "fp",
                    "expires_at": 2000,
                },
                {
                    "account_id": "expired",
                    "provider": "codex",
                    "is_default": True,
                    "subject_fingerprint": "fp",
                    "expires_at": 500,
                },
                {
                    "account_id": "other-provider",
                    "provider": "other",
                    "is_default": True,
                    "subject_fingerprint": "fp",
                    "expires_at": 2000,
                },
                {
                    "account_id": "missing-expiry",
                    "provider": "codex",
                    "is_default": False,
                    "subject_fingerprint": "fp",
                },
            ]
        }
    }
    assert compiler._eligible_accounts(idx, ()) == [("", False)]
    assert compiler._eligible_accounts(idx, ("fp",)) == [
        ("default", True),
        ("b", False),
    ]
    assert compiler._eligible_accounts(idx, ("other",)) == []


def test_pricing_allowed_accepts_dict_subclass():
    class MappingLike(dict):
        pass

    offering = {"actual_pricing": MappingLike(currency="USD", input=1)}
    policy = RoutePolicy(max_input_price=1.0)
    assert compiler._pricing_allowed(offering, policy) is True
