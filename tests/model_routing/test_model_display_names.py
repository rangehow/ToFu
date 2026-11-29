"""Display names are human-readable; wire ids stay exactly as providers spell them.

Pins the naming rule in docs/MODEL_REGISTRATION.md ("Model display names").
The owner-reported registry mixed ``DeepSeek V4 Flash`` with ``deepseek-flash``
and ``Gemini 4 Argon`` with ``gemini-4-carbon``: rows whose display name was
the wire id (or a respelling of it) beside rows with a real name.

Run:
    PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 pytest tests/model_routing/test_model_display_names.py -v
"""

from __future__ import annotations

import copy
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))

import pytest

from lib.model_routing import OwnerBoundary, empty_document
from lib.model_routing.display_names import (
    audit_models,
    canonical_display_name,
    display_name_issues,
    duplicate_display_names,
    is_derived_display_name,
    resolve_display_name,
    wire_identity_conflicts,
)
from lib.model_routing.model_defaults import (
    maintained_media_directory,
    official_model_directory,
)
from lib.model_routing.repository import InMemoryModelRoutingRepository
from lib.model_routing.world_catalog import sync_world_model_catalog
from lib.provider.provider_template_recipes import load_provider_templates

pytestmark = pytest.mark.unit

_OWNER = 987654321


def _boundary() -> OwnerBoundary:
    return OwnerBoundary.create(_OWNER)


class TestCanonicalRule:
    """Every published display name is a fixed point of the canonicalizer."""

    @pytest.mark.parametrize('value, expected', [
        ('deepseek-v4.1-flash', 'DeepSeek V4.1 Flash'),
        ('gemini-4-carbon', 'Gemini 4 Carbon'),
        ('GLM-5.3-Flash', 'GLM 5.3 Flash'),
        ('qwen3.7-plus', 'Qwen 3.7 Plus'),
        ('MiniMax-M2.5-highspeed', 'MiniMax M2.5 Highspeed'),
        ('claude-fable-5-1', 'Claude Fable 5.1'),
        ('deepseek-v4.1-flash-1017', 'DeepSeek V4.1 Flash 1017'),
    ])
    def test_wire_ids_normalize_mechanically(self, value, expected):
        assert canonical_display_name(value) == expected
        assert canonical_display_name(expected) == expected

    @pytest.mark.parametrize('bad', [
        'deepseek-flash',      # bare wire id
        'gemini-4-carbon',     # bare wire id
        'GLM-5.3-Flash',       # hyphen separators
        'Hy4 preview',         # lowercase word
        'deepseek v3.2',       # lowercase version marker
    ])
    def test_non_conforming_names_are_reported(self, bad):
        issues = display_name_issues(bad, 'some-wire-id')
        assert issues

    @pytest.mark.parametrize('good', [
        'DeepSeek V4.1 Flash',
        'Gemini 4 Carbon',
        'GLM 5.3 Flash',
        'Hy4 Preview',
        'MiniMax M2.5',
        'Veo 3.1 Fast Generate 001',
    ])
    def test_conforming_names_have_no_issues(self, good):
        assert display_name_issues(good, 'wire-model-id') == []

    def test_declared_provider_name_is_kept(self):
        assert resolve_display_name('mistral-large-4-0', 'Mistral Large 4') == 'Mistral Large 4'
        assert resolve_display_name('gpt-5.6-luna', 'GPT-5.6 Luna') == 'GPT 5.6 Luna'

    def test_no_marketing_name_is_invented_from_a_price_alias(self):
        # The price card names the rolling alias after its current target; the
        # wire id is still a distinct Model and must not borrow that identity.
        assert resolve_display_name('deepseek-flash') == 'DeepSeek Flash'

    def test_placeholder_detection_separates_catalog_names_from_owner_edits(self):
        assert is_derived_display_name('gemini-4-carbon', 'gemini-4-carbon')
        assert is_derived_display_name('GLM-5.3', 'glm-5.3')
        assert is_derived_display_name('GPT-5.6 Luna', 'gpt-5.6-luna')  # price card name
        assert not is_derived_display_name('My House Model', 'gemini-4-carbon')


@pytest.fixture(scope='module')
def synced_registry():
    """The registry a fresh install publishes (insert-only world sync)."""
    repository = InMemoryModelRoutingRepository()
    boundary = _boundary()
    sync_world_model_catalog(boundary=boundary, repository=repository)
    return repository.get(boundary).document


class TestShippedCatalog:
    """The registry and the shipped templates publish no violating name."""

    def test_no_registered_model_has_a_display_name_violation(self, synced_registry):
        rows = synced_registry['models']
        assert len(rows) > 50
        violations = [row for row in audit_models(rows) if row['issues']]
        assert violations == []

    def test_authored_template_names_are_canonical(self):
        authored = {
            recipe['model_id']: recipe.get('display_name') or recipe.get('name')
            for template in load_provider_templates()
            for recipe in template.get('offering_recipes') or []
            if recipe.get('display_name') or recipe.get('name')
        }
        assert authored
        offenders = {
            model_id: name for model_id, name in authored.items()
            if display_name_issues(name, model_id)
        }
        assert offenders == {}

    def test_no_creator_lists_one_display_name_twice(self, synced_registry):
        assert duplicate_display_names(synced_registry['models']) == []

    def test_no_wire_is_bound_to_two_models(self, synced_registry):
        assert wire_identity_conflicts(synced_registry) == []

    def test_wire_ids_are_not_renamed(self, synced_registry):
        ids = {row['model_id'] for row in synced_registry['models']}
        assert {'deepseek-v4.1-flash', 'gemini-4-carbon', 'gpt-5.6-luna'} <= ids
        assert not any(' ' in model_id for model_id in ids)


def _seed(repository, model_row, display_name):
    boundary = _boundary()
    document = empty_document()
    document['creators'] = [
        {'creator_id': model_row['creator_id'], 'name': model_row['creator_id']}]
    row = copy.deepcopy(model_row)
    row['display_name'] = display_name
    document['models'] = [row]
    repository.compare_and_swap(boundary, document, expected_revision=0)
    return boundary


class TestCatalogRepair:
    """The world sync heals catalog-derived names and keeps owner edits."""

    def test_raw_id_display_name_is_replaced(self):
        row = next(r for r in official_model_directory(load_provider_templates())
                   if r['model_id'] == 'gemini-4-carbon')
        repository = InMemoryModelRoutingRepository()
        boundary = _seed(repository, row, 'gemini-4-carbon')
        sync_world_model_catalog(boundary=boundary, repository=repository)
        stored = next(r for r in repository.get(boundary).document['models']
                      if r['model_id'] == 'gemini-4-carbon')
        assert stored['display_name'] == 'Gemini 4 Carbon'

    def test_owner_chosen_display_name_wins(self):
        row = next(r for r in official_model_directory(load_provider_templates())
                   if r['model_id'] == 'gemini-4-carbon')
        repository = InMemoryModelRoutingRepository()
        boundary = _seed(repository, row, 'My Own Carbon')
        sync_world_model_catalog(boundary=boundary, repository=repository)
        stored = next(r for r in repository.get(boundary).document['models']
                      if r['model_id'] == 'gemini-4-carbon')
        assert stored['display_name'] == 'My Own Carbon'

    def test_repair_keeps_wire_model_id_untouched(self):
        row = next(r for r in official_model_directory(load_provider_templates())
                   if r['model_id'] == 'mistral-large-4-0')
        assert row['display_name'] == 'Mistral Large 4'
        assert row['model_id'] == 'mistral-large-4-0'


def _model(model_id, creator_id, display_name):
    return {'creator_id': creator_id, 'model_id': model_id,
            'display_name': display_name}


class TestRegistryConflicts:
    def test_two_models_of_one_creator_cannot_share_a_name(self):
        rows = [
            _model('gemini-3-pro-image', 'google', 'Gemini 3 Pro Image'),
            _model('gemini-3-pro-image-preview', 'google', 'Gemini 3 Pro Image'),
        ]
        assert duplicate_display_names(rows) == [{
            'creator_id': 'google', 'display_name': 'gemini 3 pro image',
            'model_ids': ['gemini-3-pro-image', 'gemini-3-pro-image-preview'],
        }]

    def test_two_creators_may_supply_the_same_model_name(self):
        rows = [
            _model('deepseek-v4-flash', 'deepseek', 'DeepSeek V4 Flash'),
            _model('deepseek-v4-flash', 'openrouter', 'DeepSeek V4 Flash'),
        ]
        assert duplicate_display_names(rows) == []

    def test_one_wire_bound_to_two_models_is_reported(self):
        document = empty_document()
        document['offerings'] = [
            {'offering_id': 'off-a', 'provider_access_id': 'access',
             'model': {'creator_id': 'deepseek', 'model_id': 'deepseek-v4.1-flash'}},
            {'offering_id': 'off-b', 'provider_access_id': 'access',
             'model': {'creator_id': 'deepseek', 'model_id': 'deepseek-v4.1-flash-1017'}},
        ]
        document['deployments'] = [
            {'deployment_id': 'dep-a', 'offering_id': 'off-a',
             'wire_model_id': 'deepseek-v4.1-flash'},
            {'deployment_id': 'dep-b', 'offering_id': 'off-b',
             'wire_model_id': 'deepseek-v4.1-flash'},
        ]
        assert wire_identity_conflicts(document) == [{
            'provider_access_id': 'access',
            'wire_model_id': 'deepseek-v4.1-flash',
            'model_refs': ['deepseek/deepseek-v4.1-flash',
                           'deepseek/deepseek-v4.1-flash-1017'],
        }]

    def test_one_wire_for_one_model_is_clean(self):
        document = empty_document()
        document['offerings'] = [
            {'offering_id': 'off-a', 'provider_access_id': 'access',
             'model': {'creator_id': 'deepseek', 'model_id': 'deepseek-v4-pro'}},
        ]
        document['deployments'] = [
            {'deployment_id': 'dep-a', 'offering_id': 'off-a',
             'wire_model_id': 'deepseek-v4-pro'},
        ]
        assert wire_identity_conflicts(document) == []
