"""A mutation without content change never advances the routing change stamp.

The revision is what every concurrent writer CASes against and what settings
and dispatch read as "model routing changed": catalog/health passes that find
nothing new must write nothing. A real concurrent commit is still rebased by
re-reading, never by relaxing the expected revision.
"""
from __future__ import annotations

import copy

import pytest

pytestmark = pytest.mark.unit

from lib.model_routing import repository as repository_module
from lib.model_routing.domain import ModelRoutingError, normalize_document
from lib.model_routing.repository import (
    InMemoryModelRoutingRepository, ModelRoutingRepository, OwnerBoundary)
from lib.storage.errors import COMMAND_ID_REUSED_MESSAGE, StorageError

BOUNDARY = OwnerBoundary.create(1)


def _document(*, revision: int = 3) -> dict:
    return normalize_document({
        "contract_version": "tofu.model-routing/v2",
        "revision": revision,
        "creators": [{"creator_id": "anthropic", "name": "Anthropic"}],
        "models": [{
            "creator_id": "anthropic", "model_id": "claude-probe",
            "display_name": "Probe", "capabilities": ["text", "tools"],
            "context_window": 200_000, "quality_rank": 1.0,
            "registration_metadata": {
                "release_date": "2026-11-12", "checked_at": "2026-11-12",
                "source_urls": ["https://example.invalid/probe"]},
            "list_pricing": {"input": 1, "output": 2, "currency": "USD",
                             "unit": "per_million_tokens"},
        }],
        "providers": [{"provider_id": "p", "name": "P", "scope": "owner"}],
        "provider_accesses": [{"provider_access_id": "pa", "provider_id": "p",
                               "enabled": True, "quota_policy": {}}],
        "connections": [{
            "connection_id": "c", "provider_access_id": "pa",
            "base_url": "http://127.0.0.1:1", "protocol": "anthropic",
            "enabled": True, "priority": 0, "extra_headers": {}}],
        "credentials": [],
        "offerings": [{
            "offering_id": "o0", "provider_access_id": "pa",
            "identity_state": "confirmed",
            "model": {"creator_id": "anthropic", "model_id": "claude-probe"},
            "enabled": True, "capabilities": ["text", "tools"],
            "context_window": 200_000, "priority": 0}],
        "deployments": [{
            "deployment_id": "d0", "offering_id": "o0", "connection_id": "c",
            "wire_model_id": "claude-probe", "enabled": True,
            "identity_confidence": "high", "probe_status": "passed",
            "priority": 0}],
    })


class _Authority:
    """Storage client + authority state, counting committed aggregates."""

    def __init__(self, document: dict):
        self.revision = int(document["revision"])
        self.document = copy.deepcopy(document)
        self.commits = 0

    def query(self, operation, payload):
        assert operation == "model_routing.get"
        return {"revision": self.revision,
                "document": copy.deepcopy(self.document),
                "updated_at": 1.0}

    def command(self, operation, payload, command_id):
        assert operation == "model_routing.commit"
        expected = int(payload["expected_revision"])
        if expected != self.revision:
            raise StorageError(
                "database_conflict",
                f"Model-routing revision changed from {expected} to {self.revision}")
        self.document = copy.deepcopy(payload["document"])
        self.revision = int(payload["document"]["revision"])
        self.commits += 1
        return {"revision": self.revision, "updated_at": 1.0}


@pytest.fixture
def notifications(monkeypatch):
    changed = []
    monkeypatch.setattr(
        repository_module, "notify_model_routing_changed",
        lambda **kwargs: changed.append(("changed", kwargs)))
    monkeypatch.setattr(
        repository_module, "mark_model_routing_secrets_changed",
        lambda **kwargs: changed.append(("secrets", kwargs)))
    return changed


def _repository(authority: _Authority) -> ModelRoutingRepository:
    repository = ModelRoutingRepository()
    repository._client = lambda write=False: authority
    return repository


def test_a_mutation_that_changes_nothing_never_commits(notifications):
    authority = _Authority(_document())
    repository = _repository(authority)

    result = repository.mutate(BOUNDARY, lambda working: None)

    assert authority.commits == 0
    assert result.revision == 3
    # No commit means no change stamp for other writers and no settings/dispatch
    # fan-out either.
    assert notifications == []


def test_an_in_place_change_still_commits(notifications):
    authority = _Authority(_document())
    repository = _repository(authority)

    def mutation(working: dict) -> None:
        working["models"][0]["display_name"] = "Renamed"

    result = repository.mutate(BOUNDARY, mutation)

    assert authority.commits == 1
    assert result.revision == 4
    assert authority.document["models"][0]["display_name"] == "Renamed"


class _RacingAuthority(_Authority):
    """Another writer wins the CAS after this caller's read, N times."""

    def __init__(self, document: dict, races: int):
        super().__init__(document)
        self.races = races

    def command(self, operation, payload, command_id):
        if self.races:
            self.races -= 1
            # The winner committed between our read and our CAS.
            self.revision += 1
            self.document['revision'] = self.revision
            raise StorageError(
                'database_conflict',
                f'Model-routing revision changed from {payload["expected_revision"]} '
                f'to {self.revision}')
        return super().command(operation, payload, command_id)


def test_a_concurrent_commit_is_rebased_not_ignored(notifications):
    authority = _Authority(_document())
    repository = _repository(authority)
    attempts = {"n": 0}

    def mutation(working: dict) -> None:
        attempts["n"] += 1
        working["models"][0]["display_name"] = f"Rename {attempts['n']}"
        if attempts["n"] == 1:
            # Another process commits between our read and our CAS.
            authority.document["models"][0]["display_name"] = "Other owner edit"
            authority.revision += 1
            authority.document["revision"] = authority.revision

    result = repository.mutate(BOUNDARY, mutation)

    assert attempts["n"] == 2
    assert authority.commits == 1
    assert result.revision == 5
    assert authority.document["models"][0]["display_name"] == "Rename 2"


def test_every_observed_cas_race_is_replayed_not_capped(notifications):
    """The retry is conflict-driven: four races in a row still converge."""
    authority = _RacingAuthority(_document(), races=4)
    repository = _repository(authority)
    attempts = {"n": 0}

    def mutation(working: dict) -> None:
        attempts["n"] += 1
        working["models"][0]["display_name"] = f"Race {attempts['n']}"

    result = repository.mutate(BOUNDARY, mutation)

    assert attempts["n"] == 5
    assert authority.races == 0
    assert authority.commits == 1
    assert result.revision == 8
    assert authority.document["models"][0]["display_name"] == "Race 5"


def test_a_non_revision_storage_conflict_is_never_replayed(notifications):
    """Only the aggregate's revision CAS miss is a replayable race."""

    class _ReusedCommand(_Authority):
        def command(self, operation, payload, command_id):
            raise StorageError('database_conflict', COMMAND_ID_REUSED_MESSAGE)

    repository = _repository(_ReusedCommand(_document()))

    with pytest.raises(StorageError) as refused:
        repository.mutate(
            BOUNDARY,
            lambda working: working['models'][0].update(display_name='Changed'))

    assert refused.value.code == 'database_conflict'
    assert refused.value.message == COMMAND_ID_REUSED_MESSAGE


def test_storage_cas_conflict_is_a_domain_revision_conflict(notifications):
    """A storage CAS failure is translated where the caller can replay it."""
    authority = _RacingAuthority(_document(), races=1)
    repository = _repository(authority)

    with pytest.raises(ModelRoutingError) as refused:
        repository.compare_and_swap(
            BOUNDARY, copy.deepcopy(authority.document), expected_revision=3)

    assert refused.value.kind == "model_routing_revision_conflict"
    assert authority.commits == 0


def test_the_in_memory_mirror_also_skips_a_no_op_mutation(notifications):
    mirror = InMemoryModelRoutingRepository()
    mirror.compare_and_swap(
        BOUNDARY, copy.deepcopy(_document()), expected_revision=0)
    before = mirror.get(BOUNDARY)

    unchanged = mirror.mutate(BOUNDARY, lambda working: None)

    assert unchanged.revision == before.revision
    assert mirror.get(BOUNDARY).revision == before.revision
    assert mirror.get(BOUNDARY).document == before.document


def test_compare_and_swap_still_refuses_a_stale_revision(notifications):
    authority = _Authority(_document())
    repository = _repository(authority)

    with pytest.raises(ModelRoutingError) as refused:
        repository.compare_and_swap(
            BOUNDARY, copy.deepcopy(authority.document), expected_revision=2)

    assert refused.value.kind == "model_routing_revision_conflict"
    assert authority.commits == 0
    # The storage CAS itself is unchanged: a stale expected revision is a
    # database_conflict, never a silent overwrite.
    with pytest.raises(StorageError) as storage_refusal:
        authority.command("model_routing.commit", {
            "expected_revision": 2,
            "document": {**copy.deepcopy(authority.document), "revision": 3},
        }, "commit:stale")
    assert storage_refusal.value.code == "database_conflict"
