"""Unified subscription companion API credit (API 增金) lifecycle and routing."""
from __future__ import annotations

import asyncio
import copy
import time

import pytest

from lib.model_routing.candidate_compiler import compile_candidates
from lib.model_routing.domain import (
    ModelRef, ModelRoutingError, NativeModelSelection,
)
from lib.model_routing.health import (
    HealthTarget, owner_health_registry, reset_owner_health_registries,
)
from lib.model_routing.repository import InMemoryModelRoutingRepository, OwnerBoundary
from lib.oauth import plan_accounts
from lib.oauth.accounts import SubscriptionAccounts
from lib.oauth.subscriptions import (
    canonical_subscription_id, channel_tier, classify_provider,
    companion_api_preset, companion_credit_provider_id,
    preferred_provider_rank, subscription_specs,
)
from tests.model_routing.test_model_routing_contract import _full_document
from tests.support.model_registration import complete_registration

pytestmark = pytest.mark.unit


def _fake_credit_verify(models=('gpt-5.4', 'gpt-5.4-mini')):
    def _verify(provider, api_key, *, base_url=None):
        from lib.oauth.subscriptions import resolve_companion_base_url

        resolved = resolve_companion_base_url(provider, base_url)
        if api_key == 'bad-key':
            raise ModelRoutingError(
                'rejected', kind='subscription_account_key_rejected')
        return {
            'ok': True,
            'model_count': len(models),
            'models': [{'model_id': mid, 'capabilities': ['text']} for mid in models],
            'source': 'probe',
            'base_url': resolved,
            'url': resolved + '/models',
            'preset': companion_api_preset(provider),
        }
    return _verify


def test_unified_directory_folds_kimi_code_and_exposes_api_credit_presets():
    specs = subscription_specs()
    ids = [row.provider_id for row in specs]
    assert 'kimi' in ids
    assert 'kimi_code' not in ids
    kimi = next(row for row in specs if row.provider_id == 'kimi')
    assert [m.method for m in kimi.accesses] == ['oauth', 'plan_key']

    assert canonical_subscription_id('kimi_code') == 'kimi'
    assert canonical_subscription_id('oauth_kimi') == 'kimi'
    assert companion_credit_provider_id('kimi_code') == 'sub_credit_kimi'

    repo = InMemoryModelRoutingRepository()
    owner = OwnerBoundary.create(11, 'credit-dir')
    directory = SubscriptionAccounts(repo).directory(owner)
    by_id = {row['provider']: row for row in directory['subscriptions']}
    assert 'kimi_code' not in by_id
    for provider_id in ('codex', 'claude', 'kimi', 'antigravity', 'opencode_go', 'bailian_coding_plan'):
        credit = by_id[provider_id]['api_credit']
        assert credit['supported'] is True
        assert credit['provider_id'] == f'sub_credit_{provider_id}'
        assert credit['default_base_url'].startswith('https://')
        assert credit['connected'] is False
        assert credit['account_count'] == 0


def test_api_credit_full_lifecycle_preserves_primary_accounts_and_defaults(monkeypatch):
    monkeypatch.setattr(plan_accounts, 'verify_api_credit_key', _fake_credit_verify())
    repo = InMemoryModelRoutingRepository()
    service = SubscriptionAccounts(repo)
    owner = OwnerBoundary.create(12, 'credit-lifecycle')

    # Add a primary Codex OAuth account and make it default.
    intent = service.begin(owner, 'codex', 0)
    oauth_id = service.complete(
        intent, verified_subject='oauth-sub-1',
        token={'access_token': 'oauth-tok'}, expires_at=32_503_679_999)
    assert service.update(owner, 'codex', oauth_id, 1, action='default') == 2

    # Attach companion API credit with default OpenAI endpoint.
    added = service.add_api_credit(
        owner, 'codex', 2, api_key='sk-openai-bonus-1', alias='Monthly Credit')
    assert added['revision'] == 3
    credit_id = added['account_id']

    # Duplicate key on same endpoint is rejected with conflict.
    with pytest.raises(ModelRoutingError) as exc:
        service.add_api_credit(owner, 'codex', 3, api_key='sk-openai-bonus-1')
    assert exc.value.kind == 'subscription_account_exists'

    # Second companion API credit with regional override endpoint succeeds.
    second = service.add_api_credit(
        owner, 'codex', 3, api_key='sk-openai-bonus-2',
        base_url='https://api.openai-proxy.example/v1', alias='Overflow')
    assert second['revision'] == 4
    second_id = second['account_id']

    # Switching api_credit default does NOT disturb primary OAuth default.
    assert service.update(owner, 'codex', second_id, 4, action='default') == 5
    inv = service.inventory(owner, 'codex')
    assert inv['default_account_id'] == oauth_id
    by_id = {row['account_id']: row for row in inv['accounts']}
    assert by_id[oauth_id]['is_default'] is True
    assert by_id[credit_id]['method'] == 'api_credit'
    assert by_id[credit_id]['is_default'] is False
    assert by_id[second_id]['is_default'] is True
    assert by_id[second_id]['base_url'] == 'https://api.openai-proxy.example/v1'

    # Directory reports connected companion credit without inflating primary seat count.
    codex_dir = next(
        row for row in service.directory(owner)['subscriptions']
        if row['provider'] == 'codex')
    assert codex_dir['account_count'] == 1
    assert codex_dir['api_credit']['connected'] is True
    assert codex_dir['api_credit']['account_count'] == 2
    assert codex_dir['api_credit']['configured_base_url'] == 'https://api.openai-proxy.example/v1'

    # Rename & rekey rotate secret cleanly.
    assert service.update(owner, 'codex', credit_id, 5, action='rename', alias='Primary Credit') == 6
    assert service.rekey_api_credit(
        owner, 'codex', credit_id, 6, api_key='sk-openai-bonus-rotated',
        base_url='https://api.openai.com/v1') == 7

    # Remove both companion credit keys -> sub_credit_codex is removed, OAuth account intact.
    assert service.update(owner, 'codex', credit_id, 7, action='remove') == 8
    assert service.update(owner, 'codex', second_id, 8, action='remove') == 9
    doc = repo.get(owner).document
    assert not any(p['provider_id'] == 'sub_credit_codex' for p in doc['providers'])
    final_inv = service.inventory(owner, 'codex')
    assert [row['account_id'] for row in final_inv['accounts']] == [oauth_id]


def test_api_credit_works_on_local_cli_antigravity_without_cli_login(monkeypatch):
    monkeypatch.setattr(
        plan_accounts, 'verify_api_credit_key',
        _fake_credit_verify(models=('gemini-2.5-pro',)))
    repo = InMemoryModelRoutingRepository()
    service = SubscriptionAccounts(repo)
    owner = OwnerBoundary.create(13, 'antigravity-credit')

    res = service.add_api_credit(
        owner, 'antigravity', 0, api_key='AIza-bonus-credit', alias='Gemini Credit')
    assert res['revision'] == 1
    inv = service.inventory(owner, 'antigravity')
    assert len(inv['accounts']) == 1
    assert inv['accounts'][0]['method'] == 'api_credit'
    assert inv['accounts'][0]['base_url'] == 'https://generativelanguage.googleapis.com/v1beta/openai'
    entry = next(
        row for row in service.directory(owner)['subscriptions']
        if row['provider'] == 'antigravity')
    assert entry['connected'] is True
    assert entry['account_count'] == 0
    assert entry['api_credit']['connected'] is True
    assert entry['api_credit']['account_count'] == 1


def test_routing_prefers_primary_then_companion_credit_then_standalone():
    reset_owner_health_registries()
    doc = complete_registration(_full_document())
    # Build three providers serving the exact same model (creator/alpha) at equal priority=100:
    # 1. oauth_codex (subscription primary)
    # 2. sub_credit_codex (companion API credit)
    # 3. openrouter (standalone paid BYO)
    base_provider = copy.deepcopy(doc['providers'][0])
    base_access = copy.deepcopy(doc['provider_accesses'][0])
    base_conn = copy.deepcopy(doc['connections'][0])
    base_cred = copy.deepcopy(doc['credentials'][0])
    base_off = copy.deepcopy(doc['offerings'][0])
    base_dep = copy.deepcopy(doc['deployments'][0])

    def build_provider(pid, *, priority=100):
        p = {**copy.deepcopy(base_provider), 'provider_id': pid, 'name': pid}
        a = {**copy.deepcopy(base_access), 'provider_access_id': f'acc_{pid}', 'provider_id': pid}
        c = {**copy.deepcopy(base_conn), 'connection_id': f'conn_{pid}', 'provider_access_id': f'acc_{pid}', 'priority': priority}
        cr = {
            **copy.deepcopy(base_cred),
            'credential_id': f'cred_{pid}',
            'provider_access_id': f'acc_{pid}',
            'kind': 'api_key',
            'secret_reference': f'mrs_{pid}',
            'authorization': {
                'connection_ids': [f'conn_{pid}'],
                'models': [{'creator_id': 'creator', 'model_id': 'alpha'}],
            },
        }
        o = {**copy.deepcopy(base_off), 'offering_id': f'off_{pid}', 'provider_access_id': f'acc_{pid}', 'priority': priority}
        d = {**copy.deepcopy(base_dep), 'deployment_id': f'dep_{pid}', 'offering_id': f'off_{pid}', 'connection_id': f'conn_{pid}', 'priority': priority}
        return p, a, c, cr, o, d

    doc['providers'], doc['provider_accesses'], doc['connections'] = [], [], []
    doc['credentials'], doc['offerings'], doc['deployments'] = [], [], []
    for pid in ('openrouter', 'sub_credit_codex', 'oauth_codex'):
        p, a, c, cr, o, d = build_provider(pid)
        doc['providers'].append(p)
        doc['provider_accesses'].append(a)
        doc['connections'].append(c)
        doc['credentials'].append(cr)
        doc['offerings'].append(o)
        doc['deployments'].append(d)

    # 1. Unpinned: subscription primary -> companion API credit -> standalone BYO.
    sel = NativeModelSelection(ModelRef('creator', 'alpha'), None, '')
    ranked = compile_candidates(doc, sel)
    assert [c.provider_id for c in ranked] == ['oauth_codex', 'sub_credit_codex', 'openrouter']
    assert 'subscription_api_credit' in ranked[1].selection_reasons

    # 2. Primary enters health cooldown -> companion API credit becomes #1 automatically!
    health = owner_health_registry(77)
    health.record_failure(
        HealthTarget('credential', 'cred_oauth_codex'),
        reason='429', cooldown_seconds=300)
    overflowed = compile_candidates(doc, sel, health=health)
    assert [c.provider_id for c in overflowed] == ['sub_credit_codex', 'openrouter']
    reset_owner_health_registries()

    # 3. Pinned to oauth_codex -> overflows to sub_credit_codex before openrouter!
    pinned = NativeModelSelection(ModelRef('creator', 'alpha'), None, 'oauth_codex')
    ranked_pinned = compile_candidates(doc, pinned)
    assert [c.provider_id for c in ranked_pinned] == ['oauth_codex', 'sub_credit_codex', 'openrouter']
    assert 'subscription_credit_overflow' in ranked_pinned[1].selection_reasons

    # 4. Explicit owner priority on openrouter (priority=10) still wins.
    doc['offerings'][0]['priority'] = 10
    prioritized = compile_candidates(doc, sel)
    assert prioritized[0].provider_id == 'openrouter'


def test_http_api_credit_command_wire(monkeypatch):
    from quart import g
    from lib.api_keys import local_admin_context
    from lib.api_v4 import attach_v4_envelope, copy_blueprint_to_v4
    from lib.app.app_factory import create_base_app
    from lib.http_transport.error_handlers import register_http_error_handlers
    from lib.identity import PrincipalContext
    from routes.api_v1 import oauth_accounts
    from routes.api_v1.oauth import api_v1_oauth_bp

    repo = InMemoryModelRoutingRepository()
    monkeypatch.setattr(oauth_accounts, 'ModelRoutingRepository', lambda: repo)
    monkeypatch.setattr(plan_accounts, 'verify_api_credit_key', _fake_credit_verify())

    app = create_base_app(__name__, {'TESTING': True})
    register_http_error_handlers(app)
    app.register_blueprint(attach_v4_envelope(copy_blueprint_to_v4(api_v1_oauth_bp, name='oauth_credit_v4')))

    @app.before_request
    async def identity():
        g.auth_ctx = local_admin_context()
        g.principal_context = PrincipalContext.user(
            subject_id='credit-wire', owner_user_id=61, tenant_id='credit-wire')

    async def exercise():
        client = app.test_client()
        add = await client.post('/api/v4/oauth/accounts/commands', json={
            'provider': 'claude', 'action': 'add', 'method': 'api_credit',
            'api_key': 'sk-ant-api03-bonus', 'alias': 'Anthropic Credit',
            'expected_revision': 0,
        })
        assert add.status_code == 200, await add.get_data(as_text=True)
        body = (await add.get_json())['data']
        assert 'sk-ant-api03-bonus' not in (await add.get_data(as_text=True))
        account_id = body['account_id']

        inv = (await (await client.get('/api/v4/oauth/accounts?provider=claude')).get_json())['data']
        assert len(inv['accounts']) == 1
        assert inv['accounts'][0]['method'] == 'api_credit'
        assert inv['accounts'][0]['base_url'] == 'https://api.anthropic.com/v1'

        # Invalid URL rejected with 400.
        bad = await client.post('/api/v4/oauth/accounts/commands', json={
            'provider': 'claude', 'action': 'add', 'method': 'api_credit',
            'api_key': 'sk-ant-api03-other', 'base_url': 'file:///etc/passwd',
            'expected_revision': inv['revision'],
        })
        assert bad.status_code == 400

        # Remove cleans up cleanly.
        rem = await client.post('/api/v4/oauth/accounts/commands', json={
            'provider': 'claude', 'action': 'remove',
            'account_id': account_id, 'expected_revision': inv['revision'],
        })
        assert rem.status_code == 200
        inv2 = (await (await client.get('/api/v4/oauth/accounts?provider=claude')).get_json())['data']
        assert inv2['accounts'] == []

    asyncio.run(exercise())


def test_classify_provider_and_tiers_match_contract():
    plans = {'opencode_go', 'bailian_coding_plan'}
    assert classify_provider('oauth_codex', plans) == ('subscription_primary', 'codex')
    assert classify_provider('opencode_go', plans) == ('subscription_primary', 'opencode_go')
    assert classify_provider('sub_credit_codex', plans) == ('subscription_api_credit', 'codex')
    assert classify_provider('openrouter', plans) == ('standalone', None)
    assert channel_tier('oauth_codex', plans) < channel_tier('sub_credit_codex', plans) < channel_tier('openrouter', plans)
    assert preferred_provider_rank('oauth_codex', 'oauth_codex', plans) == 0
    assert preferred_provider_rank('sub_credit_codex', 'oauth_codex', plans) == 1
    assert preferred_provider_rank('openrouter', 'oauth_codex', plans) == 2


def test_kimi_unified_plan_key_and_api_credit(monkeypatch):
    monkeypatch.setattr(
        plan_accounts, 'verify_plan_key',
        lambda provider, api_key: {
            'ok': True, 'model_count': 1,
            'models': [{'model_id': 'kimi-for-coding', 'capabilities': ['text']}],
        })
    monkeypatch.setattr(
        plan_accounts, 'verify_api_credit_key',
        _fake_credit_verify(models=('kimi-k2-0905-preview',)))

    repo = InMemoryModelRoutingRepository()
    service = SubscriptionAccounts(repo)
    owner = OwnerBoundary.create(14, 'kimi-unified')

    plan_res = service.add_plan(owner, 'kimi_code', 0, api_key='sk-kimi-plan-1', alias='Kimi Code')
    credit_res = service.add_api_credit(
        owner, 'kimi', plan_res['revision'],
        api_key='sk-moonshot-bonus-1', alias='Moonshot 增金')

    inv = service.inventory(owner, 'kimi')
    methods = {row['account_id']: row['method'] for row in inv['accounts']}
    assert methods == {
        plan_res['account_id']: 'api_key',
        credit_res['account_id']: 'api_credit',
    }
    kimi_dir = next(
        row for row in service.directory(owner)['subscriptions']
        if row['provider'] == 'kimi')
    assert kimi_dir['connected'] is True
    assert kimi_dir['account_count'] == 1
    assert kimi_dir['api_credit']['connected'] is True
    assert kimi_dir['api_credit']['account_count'] == 1

    # Remove plan key via unified 'kimi' provider name works cleanly.
    rev = service.update(owner, 'kimi', plan_res['account_id'], credit_res['revision'], action='remove')
    inv_after = service.inventory(owner, 'kimi')
    assert [row['account_id'] for row in inv_after['accounts']] == [credit_res['account_id']]
    assert rev > credit_res['revision']


def test_verify_api_credit_key_checks_egress_and_discovers_models(monkeypatch):
    from lib.llm_dispatch import discovery

    seen = {}

    def fake_discover(base_url, api_key, **kwargs):
        seen['base_url'] = base_url
        seen['protocol'] = kwargs.get('protocol')
        models = [{'model_id': 'claude-sonnet-4-5', 'capabilities': ['text']}]
        if kwargs.get('return_effective'):
            return models, base_url
        return models

    monkeypatch.setattr(discovery, 'discover_models', fake_discover)
    listing = plan_accounts.verify_api_credit_key('claude', 'sk-ant-ok')
    assert listing['ok'] is True
    assert seen['base_url'] == 'https://api.anthropic.com/v1'

    with pytest.raises(ModelRoutingError) as exc:
        plan_accounts.verify_api_credit_key(
            'claude', 'sk-ant-ok', base_url='http://169.254.169.254/latest/meta-data')
    assert exc.value.kind == 'subscription_account_base_url_invalid'
