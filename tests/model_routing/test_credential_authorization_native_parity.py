"""Pure-Rust credential authorization rules and precedence."""
from __future__ import annotations

import pytest

from lib.model_routing import candidate_compiler as compiler
from lib.model_routing.domain import ModelRef

pytestmark = pytest.mark.unit

REF = ModelRef("creator", "model")


def _credential(**overrides):
    authorization = {
        "connection_ids": ["conn"],
        "models": [{"creator_id": "creator", "model_id": "model"}],
    }
    authorization.update(overrides.pop("authorization", {}))
    credential = {
        "credential_id": "cred",
        "kind": "api_key",
        "authorization": authorization,
    }
    credential.update(overrides)
    return credential


def _check(
    credential, *, connection_id="conn", model_ref=REF, wire="wire-1", revoked=None
):
    result = compiler._credential_authorization(
        credential,
        connection_id=connection_id,
        model_ref=model_ref,
        wire_model_id=wire,
        revoked_grants=revoked or {},
    )
    assert isinstance(result[1], tuple)
    return result


def test_connection_scope_is_checked_first():
    assert _check(_credential(), connection_id="other") == (
        "credential_connection_denied",
        (),
    )


def test_legacy_pending_selection_depends_on_automatic_grants():
    assert _check(_credential(), model_ref=None) == (None, ())
    credential = _credential(
        authorization={
            "codex_account_grants": {
                "acct": [
                    {
                        "creator_id": "creator",
                        "model_id": "model",
                        "wire_model_id": "wire-1",
                    }
                ],
            }
        }
    )
    assert _check(credential, model_ref=None) == ("credential_model_denied", ())


def test_direct_model_grant_allows_or_excludes_one_wire():
    assert _check(_credential()) == (None, ())
    excluded = _credential(
        authorization={
            "models": [
                {
                    "creator_id": "creator",
                    "model_id": "model",
                    "excluded_wire_model_ids": ["wire-1", "wire-2"],
                }
            ]
        }
    )
    assert _check(excluded) == ("credential_wire_denied", ())
    assert _check(excluded, wire="wire-3") == (None, ())


def test_missing_direct_grant_requires_an_oauth_account_grant():
    credential = _credential(
        authorization={"models": [{"creator_id": "creator", "model_id": "other"}]}
    )
    assert _check(credential) == ("credential_model_denied", ())
    credential["kind"] = "oauth"
    credential["authorization"]["codex_account_grants"] = {
        "acct-b": [
            {"creator_id": "creator", "model_id": "model", "wire_model_id": "wire-1"}
        ],
        "acct-a": [
            {"creator_id": "creator", "model_id": "model", "wire_model_id": "wire-1"}
        ],
        "other": [
            {
                "creator_id": "creator",
                "model_id": "model",
                "wire_model_id": "different",
            }
        ],
    }
    assert _check(credential) == (None, ("acct-a", "acct-b"))


def test_non_oauth_or_wire_mismatch_is_denied():
    credential = _credential(
        authorization={
            "models": [],
            "codex_account_grants": {
                "acct": [
                    {
                        "creator_id": "creator",
                        "model_id": "model",
                        "wire_model_id": "other-wire",
                    }
                ],
            },
        }
    )
    assert _check(credential) == ("credential_model_denied", ())
    credential["kind"] = "oauth"
    assert _check(credential) == ("credential_model_denied", ())
    assert _check(credential, wire="other-wire") == (None, ("acct",))


def test_revoked_grants_deny_model_or_wire_before_account_rotation():
    credential = _credential(
        kind="oauth",
        authorization={
            "models": [],
            "codex_account_grants": {
                "acct": [
                    {
                        "creator_id": "creator",
                        "model_id": "model",
                        "wire_model_id": "wire-1",
                    }
                ],
            },
        },
    )
    key = ("cred", "creator", "model")
    assert _check(
        credential,
        revoked={key: {"model_revoked": True, "excluded_wire_model_ids": []}},
    ) == ("credential_model_denied", ())
    assert _check(
        credential,
        revoked={key: {"model_revoked": False, "excluded_wire_model_ids": ["wire-1"]}},
    ) == ("credential_wire_denied", ())
    assert _check(
        credential,
        revoked={key: {"model_revoked": False, "excluded_wire_model_ids": ["wire-2"]}},
    ) == (None, ("acct",))
    assert _check(
        credential,
        revoked={
            ("other", "creator", "model"): {
                "model_revoked": True,
                "excluded_wire_model_ids": [],
            }
        },
    ) == (None, ("acct",))


def test_direct_grant_wins_over_account_rotation():
    credential = _credential(
        kind="oauth",
        authorization={
            "models": [
                {
                    "creator_id": "creator",
                    "model_id": "model",
                    "excluded_wire_model_ids": ["wire-1"],
                }
            ],
            "codex_account_grants": {
                "acct": [
                    {
                        "creator_id": "creator",
                        "model_id": "model",
                        "wire_model_id": "wire-1",
                    }
                ],
            },
        },
    )
    assert _check(credential) == ("credential_wire_denied", ())
