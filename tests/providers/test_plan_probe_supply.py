"""A subscription plan's members come from that plan's own model listing.

A plan-key template is a cold-start fallback. It supplies the capability facts
(context window, reasoning profile, wire ids) for the models the plan lists,
but it never decides membership and never adds a model the plan does not serve.
A listed row no recipe authors joins only when it *declares* chat supply, and
shared admission (``lib/model_routing/registration``) still decides whether any
candidate is a ready Model or a non-callable draft.
"""

from __future__ import annotations

import copy
import json
from unittest import mock

import pytest

from lib.model_routing import (
    InMemoryModelRoutingRepository, OwnerBoundary, empty_document,
    normalize_document)
from lib.model_routing.domain import ModelRoutingError
from lib.oauth import plan_accounts
from lib.oauth.accounts import SubscriptionAccounts
from lib.provider.provider_template_recipes import (
    compile_provider_template_bundle, load_provider_templates)

pytestmark = pytest.mark.unit

# Two different subscription plans, each with an authored roster.
OPEnCODE_PLAN = 'opencode_go'
ARK_PLAN = 'ark_coding_plan'
COMMAND_CODE_PLAN = 'command_code'
OPENDESIGN_PLAN = 'opendesign'


def _template(key: str) -> dict:
    return next(row for row in load_provider_templates() if row['key'] == key)


def _authored_wires(key: str) -> list[str]:
    return sorted({str(wire) for recipe in _template(key)['offering_recipes']
                   for wire in (recipe.get('request_ids') or [recipe['model_id']])})


def _listing(*wires: str) -> list[dict]:
    """Bare discovery rows: capabilities inferred from the id, no declarations."""
    return [{'model_id': wire, 'capabilities': ['text']} for wire in wires]


def _offering_identities(document: dict, provider: str) -> set[str]:
    access = plan_accounts.plan_access(document, provider)
    return {
        str((row.get('model') or {}).get('model_id')
            or row.get('pending_model_id') or '')
        for row in document['offerings']
        if row.get('provider_access_id') == access['provider_access_id']
    }


def _merged_document(key: str, probed_models) -> dict:
    """One plan access merged from the authored template and a listing."""
    document = empty_document()
    plan_accounts.merge_plan_provider(
        document, key, probed_models=probed_models)
    return document


def _admitted(bundle: dict) -> dict:
    """Run one compiled bundle through the shared admission boundary."""
    empty = empty_document()
    document = {
        **empty,
        'creators': bundle['creators'], 'models': bundle['models'],
        'providers': [bundle['provider']],
        'provider_accesses': [bundle['provider_access']],
        'connections': bundle['connections'],
        'credentials': [{**row, 'secret_reference': 'mrs_' + 'b' * 32}
                        for row in bundle['credentials']],
        'offerings': bundle['offerings'], 'deployments': bundle['deployments'],
    }
    from lib.model_routing.registration import prepare_registration_document
    return prepare_registration_document(document, previous=empty)


def _routing_candidates(document: dict, provider: str, offering_id: str) -> list:
    from lib.model_routing import NativeModelSelection, ProviderOfferingRef
    from lib.model_routing.routing import RouteCandidateCompiler

    return RouteCandidateCompiler(document).compile(NativeModelSelection(
        None, ProviderOfferingRef(provider, offering_id)))


@pytest.mark.parametrize('key', [OPEnCODE_PLAN, ARK_PLAN,
                              COMMAND_CODE_PLAN, OPENDESIGN_PLAN])
def test_probe_success_leaves_only_the_listed_models(key):
    authored = _authored_wires(key)
    listed, unlisted = authored[:2], authored[-1]

    bundle = compile_provider_template_bundle(
        key, probed_models=_listing(*listed))

    # Membership is the listing: no authored wire the plan did not report.
    assert {row['wire_model_id'] for row in bundle['deployments']} == set(listed)
    assert unlisted not in {row['wire_model_id'] for row in bundle['deployments']}

    document = normalize_document(_merged_document(key, _listing(*listed)))
    identities = _offering_identities(document, key)
    published = {
        str((row.get('model') or {}).get('model_id') or row.get('pending_model_id'))
        for row in bundle['offerings']}
    assert identities == published
    assert len(_template(key)['offering_recipes']) > len(identities)


def test_template_capability_facts_only_describe_listed_ids():
    # Kimi K3 keeps the template's published window and its plan ladder even
    # when no other template model is listed.
    bundle = compile_provider_template_bundle(
        'opencode_go', probed_models=_listing('kimi-k3'))
    offering = next(row for row in bundle['offerings'])
    # The plan's published 1M window, bounded by the Model's official window.
    assert offering['context_window'] == 1000000
    deployment = next(row for row in bundle['deployments'])
    assert deployment['wire_model_id'] == 'kimi-k3'
    from lib.model_routing.inference import resolve_inference_profile
    profile = resolve_inference_profile(
        offering=offering, connection=bundle['connections'][0],
        deployment=deployment)
    assert profile['reasoning']['supported_efforts'] == ['max']


def test_declared_probe_only_row_is_registered_as_a_draft():
    # A listed row the template never authored may still be registered when
    # the listing itself declares chat supply; missing facts keep it a draft.
    listed = {
        'model_id': 'deepseek-v4.1-flash', 'capabilities': ['text'],
    }
    declared = {
        'model_id': 'acme-brand-new', 'capabilities': ['text'],
        'api_faces': ['chat.completions'],
    }
    bundle = compile_provider_template_bundle(
        'opencode_go', probed_models=[listed, declared])
    assert {row['wire_model_id'] for row in bundle['deployments']} == {
        'deepseek-v4.1-flash', 'acme-brand-new'}

    document = _admitted(bundle)
    staged = next(row for row in document['offerings']
                  if row.get('pending_model_id') == 'acme-brand-new')
    # No authored identity and no maintained facts: provider-scoped, no Model
    # row, and therefore no callable route.
    assert staged['identity_state'] == 'pending_identity'
    assert 'model' not in staged
    assert _routing_candidates(
        document, 'opencode_go', staged['offering_id']) == []


def test_undeclared_or_non_chat_listing_rows_do_not_become_supply():
    authored = _authored_wires('opencode_go')[:1]
    bundle = compile_provider_template_bundle(
        'opencode_go',
        probed_models=[
            *_listing(*authored),
            # The plan's own exclusions: a free-tier row, a declared
            # non-chat row, and a row that declares nothing at all.
            {'model_id': 'beam-free', 'capabilities': ['text'],
             'included_in_plans': []},
            {'model_id': 'gemini-embedding-2', 'capabilities': ['embedding'],
             'declared_type': 'embedding'},
            {'model_id': 'jev-1.14', 'capabilities': ['text']},
        ])
    wires = {row['wire_model_id'] for row in bundle['deployments']}
    assert wires == set(authored)
    assert not {'beam-free', 'gemini-embedding-2', 'jev-1.14'} & wires


def test_known_identity_without_facts_is_admitted_as_a_draft():
    from lib.model_routing.model_defaults import official_model_directory

    # The plan lists an id whose identity we can name but whose facts are not
    # maintained: admission must keep it non-callable and say what is missing.
    directory = official_model_directory(load_provider_templates()) + [{
        'creator_id': 'acme', 'model_id': 'acme-new-1', 'name': 'Acme New',
        'capabilities': ['text'], 'context_window': 200000}]
    listed = _authored_wires(ARK_PLAN)[:1]
    bundle = compile_provider_template_bundle(
        ARK_PLAN,
        probed_models=[*_listing(*listed),
                       {'model_id': 'acme-new-1', 'capabilities': ['text'],
                        'api_faces': ['chat.completions']}],
        official_directory=directory)
    admitted = _admitted(bundle)
    draft = next(row for row in admitted['models']
                 if (row['creator_id'], row['model_id']) == ('acme', 'acme-new-1'))
    assert draft['registration_state'] in {'pending_metadata', 'pending_validation'}
    assert any('registration_metadata' in issue
               for issue in draft['registration_issues'])
    offering = next(row for row in admitted['offerings']
                    if (row.get('model') or {}).get('model_id') == 'acme-new-1')
    assert _routing_candidates(
        admitted, ARK_PLAN, offering['offering_id']) == []


def test_unlisted_template_models_are_structurally_withdrawn():
    document = _merged_document(OPEnCODE_PLAN, None)  # authored full roster
    before = {row['wire_model_id'] for row in document['deployments']}
    assert len(before) == len(_authored_wires(OPEnCODE_PLAN))

    # Owner supply (an Offering no recipe authors) and a sync-owned pending
    # row are not template membership and must survive the sweep.
    access = plan_accounts.plan_access(document, OPEnCODE_PLAN)
    owner_offering = {
        'offering_id': 'off_owner_supply',
        'provider_access_id': access['provider_access_id'],
        'identity_state': 'pending_identity', 'pending_model_id': 'owner/model-x',
        'enabled': True, 'stale': False, 'capabilities': ['text'],
        'context_window': 128000, 'priority': 900, 'inherited_model_fields': [],
    }
    document['offerings'].append(owner_offering)
    document['deployments'].append({
        'deployment_id': 'dep_owner_supply', 'offering_id': 'off_owner_supply',
        'connection_id': document['connections'][0]['connection_id'],
        'wire_model_id': 'owner-wire-x', 'identity_confidence': 'pending',
        'probe_status': 'unprobed', 'priority': 900,
    })
    csync = copy.deepcopy(owner_offering)
    csync['offering_id'] = 'csync-offering-' + 'c' * 24
    csync['pending_model_id'] = 'csync/model-y'
    document['offerings'].append(csync)
    document['deployments'].append({
        **copy.deepcopy(document['deployments'][-1]),
        'deployment_id': 'dep_csync', 'offering_id': csync['offering_id'],
        'wire_model_id': 'csync-wire-y',
    })

    withdrawn = plan_accounts.reconcile_plan_supply(
        document, OPEnCODE_PLAN, _listing('kimi-k3'))

    assert withdrawn
    assert {row['wire_model_id'] for row in document['deployments']
            if row['offering_id'] != csync['offering_id']} == {
                'kimi-k3', 'owner-wire-x'}
    identities = _offering_identities(document, OPEnCODE_PLAN)
    assert {'kimi-k3', 'owner/model-x', 'csync/model-y'} <= identities
    assert 'MiniMax-M3' not in identities and 'LongCat-2.5' not in identities
    grants = {grant['model_id'] for credential in document['credentials']
              if credential['provider_access_id'] == access['provider_access_id']
              for grant in credential['authorization']['models']}
    assert 'MiniMax-M3' not in grants
    # Nothing left over from the authored roster beyond the listed wire.
    assert {row['wire_model_id'] for row in document['deployments']
            if row['wire_model_id'] in before} == {'kimi-k3'}


def test_connecting_a_key_reconciles_an_existing_template_install(plan_boundary):
    # A plan access installed without a probe (cold-start template install,
    # or the generic Add-provider picker) converges when its key arrives.
    from lib.model_routing import normalize_document

    repo = InMemoryModelRoutingRepository()
    document = normalize_document(_merged_document(OPEnCODE_PLAN, None))
    document['credentials'] = []
    document['subscription_accounts'] = []
    repo.compare_and_swap(plan_boundary, document, expected_revision=0)
    assert {row['wire_model_id'] for row in document['deployments']} == set(
        _authored_wires(OPEnCODE_PLAN))

    listed = _listing('kimi-k3')
    with mock.patch.object(plan_accounts, 'verify_plan_key',
                           lambda provider, key: {'ok': True, 'models': listed,
                                                  'url': 'https://plan.test/models'}):
        SubscriptionAccounts(repo).add_plan(
            plan_boundary, OPEnCODE_PLAN, 1, api_key='sk-plan')

    after = repo.get(plan_boundary).document
    assert {row['wire_model_id'] for row in after['deployments']} == {'kimi-k3'}


def _connect_plan(repo, boundary, *, record_listing: bool):
    """Connect OpenCode Go with a stored key, optionally recording a listing."""
    rows = _listing(*_authored_wires(OPEnCODE_PLAN))
    with mock.patch.object(plan_accounts, 'verify_plan_key',
                           lambda provider, key: {'ok': True, 'models': rows,
                                                  'url': 'https://plan.test/models'}):
        accounts = SubscriptionAccounts(repo)
        if not record_listing:
            with mock.patch.object(plan_accounts, 'record_plan_catalog',
                                   lambda *a, **k: True):
                accounts.add_plan(boundary, OPEnCODE_PLAN, 0, api_key='sk-plan')
        else:
            accounts.add_plan(boundary, OPEnCODE_PLAN, 0, api_key='sk-plan')


@pytest.fixture
def plan_boundary(tmp_path, monkeypatch):
    """Isolated owner config so recorded listings stay in the test tree."""
    from lib.provider import subscription_catalog

    monkeypatch.setattr(
        subscription_catalog, 'config_path',
        lambda *parts: str(tmp_path.joinpath(*parts)))
    return OwnerBoundary.create(11, 'plan-supply')


@pytest.fixture
def connected_plan(plan_boundary):
    """A connected OpenCode Go plan with a recorded listing and stored key."""
    repo = InMemoryModelRoutingRepository()
    _connect_plan(repo, plan_boundary, record_listing=True)
    return plan_boundary, repo


def _unreachable(*_args, **_kwargs):
    raise ModelRoutingError('listing unavailable',
                            kind='provider_listing_unavailable')


def test_unreachable_probe_keeps_the_last_recorded_listing(connected_plan):
    from lib.provider import subscription_catalog

    boundary, repo = connected_plan
    revision = repo.get(boundary).revision
    assert subscription_catalog.load_last_good(boundary, OPEnCODE_PLAN)

    result = plan_accounts.refresh_plan_supply(
        boundary, OPEnCODE_PLAN, repository=repo, probe=_unreachable)

    document = repo.get(boundary).document
    assert result['catalog_source'] == 'last_good'
    assert result['withdrawn'] == []
    assert repo.get(boundary).revision == revision
    assert {row['wire_model_id'] for row in document['deployments']} == set(
        _authored_wires(OPEnCODE_PLAN))


def test_unreachable_probe_without_a_listing_keeps_the_template(plan_boundary):
    repo = InMemoryModelRoutingRepository()
    _connect_plan(repo, plan_boundary, record_listing=False)
    revision = repo.get(plan_boundary).revision

    result = plan_accounts.refresh_plan_supply(
        plan_boundary, OPEnCODE_PLAN, repository=repo, probe=_unreachable)

    document = repo.get(plan_boundary).document
    assert result['catalog_source'] == 'template'
    assert result['withdrawn'] == []
    assert repo.get(plan_boundary).revision == revision
    assert {row['wire_model_id'] for row in document['deployments']} == set(
        _authored_wires(OPEnCODE_PLAN))


def test_probe_success_is_recorded_and_withdraws_unlisted_rows(connected_plan):
    from lib.provider import subscription_catalog

    boundary, repo = connected_plan
    result = plan_accounts.refresh_plan_supply(
        boundary, OPEnCODE_PLAN, repository=repo,
        probe=lambda provider, key: {'ok': True, 'url': 'https://plan.test/models',
                                     'models': _listing('deepseek-v4.1-flash')})

    assert result['catalog_source'] == 'probe'
    assert result['withdrawn']
    document = repo.get(boundary).document
    assert {row['wire_model_id'] for row in document['deployments']} == {
        'deepseek-v4.1-flash'}
    # The listing itself is the durable cold-start baseline.
    assert [row['model_id'] for row in subscription_catalog.load_last_good(
        boundary, OPEnCODE_PLAN)] == ['deepseek-v4.1-flash']


def test_catalog_sync_withdraws_unlisted_plan_models(connected_plan, monkeypatch):
    """The installed-card path: a sync pass reconciles authored leftovers."""
    from lib.llm_dispatch import provider_catalog_sync

    monkeypatch.delenv('TOFU_MODEL_CATALOG_SYNC', raising=False)
    boundary, repo = connected_plan
    stats = provider_catalog_sync.sweep_once(
        discover=lambda base_url, api_key: _listing('kimi-k3'),
        boundary=boundary, repository=repo)

    assert stats['plan_withdrawn'], stats
    document = repo.get(boundary).document
    assert {row['wire_model_id'] for row in document['deployments']} == {'kimi-k3'}


def test_catalog_sync_never_promotes_undeclared_plan_rows(connected_plan,
                                                          monkeypatch):
    from lib.llm_dispatch import provider_catalog_sync

    monkeypatch.delenv('TOFU_MODEL_CATALOG_SYNC', raising=False)
    boundary, repo = connected_plan
    authored = _authored_wires(OPEnCODE_PLAN)
    provider_catalog_sync.sweep_once(
        discover=lambda base_url, api_key: [
            *_listing(*authored), {'model_id': 'jev-1.14', 'capabilities': ['text']}],
        boundary=boundary, repository=repo)

    document = repo.get(boundary).document
    assert 'jev-1.14' not in _offering_identities(document, OPEnCODE_PLAN)
    assert {row['wire_model_id'] for row in document['deployments']} == set(authored)


def test_user_tier_plan_template_is_also_probe_first(tmp_path, monkeypatch):
    # bailian_token_plan exists only as an owner-tier template written by the
    # probe route; membership must still come from the listing, not from the
    # stored recipe list.
    import lib.config_dir

    templates_dir = tmp_path / 'provider_templates'
    templates_dir.mkdir()
    (templates_dir / 'bailian_token_plan.json').write_text(json.dumps({
        'recipe_version': 'tofu.provider-offering-recipe/v1',
        'key': 'bailian_token_plan', 'name': 'Bailian Token Plan',
        'brand': 'alibaba', 'category': 'subscription', 'catalog_mode': 'curated',
        'base_url': 'https://dashscope.aliyuncs.com/compatible-mode/v1',
        'subscription': {'key_console_url': 'https://bailian.console.aliyun.com/'},
        'offering_recipes': [
            {'model_id': 'qwen4-max'},
            {'model_id': 'wan3.0-video'},
        ],
    }), encoding='utf-8')
    real_config_path = lib.config_dir.config_path
    monkeypatch.setattr(
        lib.config_dir, 'config_path',
        lambda *parts: str(tmp_path.joinpath(*parts)) if parts and parts[0] == 'provider_templates'
        else real_config_path(*parts))

    assert 'bailian_token_plan' in {row['key'] for row in load_provider_templates()}
    listed = [{'model_id': 'qwen4-max', 'capabilities': ['text']}]
    bundle = compile_provider_template_bundle(
        'bailian_token_plan', probed_models=listed)
    assert {row['wire_model_id'] for row in bundle['deployments']} == {'qwen4-max'}
    # wan3.0-video is authored here, but the plan's listing did not report it.
    assert 'wan3.0-video' not in {row['wire_model_id']
                                  for row in bundle['deployments']}
