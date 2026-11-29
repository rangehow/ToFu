"""Owner tier selection is private, owner-scoped, revisioned owner data."""

from __future__ import annotations

import pytest

pytestmark = pytest.mark.unit

from lib.model_routing.domain import (
    ModelRoutingError,
    empty_document,
    public_projection,
)
from lib.model_routing.repository import (
    InMemoryModelRoutingRepository,
    OwnerBoundary,
)
from lib.oauth import subscription_tiers as tiers
from lib.oauth.accounts import SubscriptionAccounts


def _service():
    return SubscriptionAccounts(InMemoryModelRoutingRepository())


def test_select_and_clear_tier_are_owner_scoped_owner_data():
    service = _service()
    boundary = OwnerBoundary.create(42, 'tenant-a')

    revision = service.select_tier(boundary, 'opencode_go', 'Go Plus', 0)

    assert revision == 1
    assert tiers.tier_selections(
        service.repository.get(boundary).document) == {'opencode_go': 'Go Plus'}
    # A different owner (or tenant) never sees another owner's choice.
    assert tiers.tier_selections(
        service.repository.get(OwnerBoundary.create(43, 'tenant-a')).document) == {}

    revision = service.clear_tier(boundary, 'opencode_go', revision)

    assert revision == 2
    # The explicit clear is stored, so a provider hint cannot silently rank it.
    assert tiers.tier_selections(
        service.repository.get(boundary).document) == {'opencode_go': None}


def test_generic_routing_writes_preserve_tiers_and_cannot_change_them():
    service = _service()
    boundary = OwnerBoundary.create(42, 'tenant-a')
    service.select_tier(boundary, 'opencode_go', 'Go Plus', 0)

    authority = service.repository.get(boundary)
    without_private = {key: value for key, value in authority.document.items()
                       if key != tiers.TIER_FIELD}
    service.repository.compare_and_swap(
        boundary, without_private, expected_revision=authority.revision)

    assert tiers.tier_selections(
        service.repository.get(boundary).document) == {'opencode_go': 'Go Plus'}

    authority = service.repository.get(boundary)
    with pytest.raises(ModelRoutingError) as error:
        service.repository.compare_and_swap(
            boundary,
            {**authority.document, tiers.TIER_FIELD: {'opencode_go': 'Go'}},
            expected_revision=authority.revision)
    assert error.value.kind == 'subscription_tier_lifecycle_required'


def test_public_projection_omits_the_private_tier_selection():
    document = {**empty_document(),
                tiers.TIER_FIELD: {'opencode_go': 'Go Plus'}}

    assert tiers.TIER_FIELD not in public_projection(document)


def test_tier_selection_rejects_single_tier_and_unknown_tiers():
    service = _service()
    boundary = OwnerBoundary.create(42, 'tenant-a')

    with pytest.raises(ModelRoutingError) as error:
        service.select_tier(boundary, 'bailian_coding_plan', 'Pro', 0)
    assert error.value.kind == 'subscription_tier_invalid'

    with pytest.raises(ModelRoutingError) as error:
        service.select_tier(boundary, 'opencode_go', 'Not a published tier', 0)
    assert error.value.kind == 'subscription_tier_invalid'


@pytest.mark.parametrize('value', [
    [],
    {'Bad Provider': 'Go'},
    {'opencode_go': 3},
    {'opencode_go': ''},
    {'opencode_go': 'x' * 129},
])
def test_invalid_tier_maps_are_rejected(value):
    with pytest.raises(ModelRoutingError):
        tiers.normalize_subscription_tiers(value)


def test_a_saved_tier_that_left_the_catalogue_stays_unranked():
    from lib.oauth.subscription_pricing import (
        MISSING_TIER_SELECTION_INVALID,
        subscription_price,
    )

    state = subscription_price('opencode_go', 7.0, selected_tier='Retired')

    assert state['status'] == 'unknown'
    assert state['missing'] == MISSING_TIER_SELECTION_INVALID
    assert 'selected' not in state


def test_a_stale_revision_is_a_typed_conflict():
    service = _service()
    boundary = OwnerBoundary.create(42, 'tenant-a')
    service.select_tier(boundary, 'opencode_go', 'Go Plus', 0)

    with pytest.raises(ModelRoutingError) as error:
        service.select_tier(boundary, 'opencode_go', 'Go', 0)
    assert error.value.kind == 'model_routing_revision_conflict'
