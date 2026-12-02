"""End-to-end browser verification for unified Subscriptions + Companion API Credits,
Providers source filters/custom dialog/cross-link, and Models unified theme."""
from urllib.parse import parse_qs, urlparse

import pytest

pytestmark = pytest.mark.visual


def test_subscription_api_credit_providers_and_models_ui(browser, live_server, tmp_path):
    from playwright.sync_api import expect
    from lib.model_routing.domain import empty_document

    context = browser.new_context(viewport={'width': 1280, 'height': 920}, service_workers='block')
    context.add_init_script(
        "localStorage.setItem('tofu_ui_lang','zh');"
        "localStorage.setItem('tofu_onboarding_v1_done','1');"
    )
    origin = urlparse(live_server).netloc

    state = {
        'revision': 5,
        'accounts': [
            {
                'account_id': 'oa_' + '1' * 32,
                'alias': '主订阅账号',
                'status': 'authorized',
                'method': 'oauth',
                'credential_id': '',
                'is_default': True,
                'key_hint': '',
                'expires_at': 1_900_000_000,
            },
        ],
        'commands': [],
    }

    routing = empty_document()
    routing['creators'] = [
        {'creator_id': 'openai', 'name': 'OpenAI'},
        {'creator_id': 'anthropic', 'name': 'Anthropic'},
    ]
    routing['models'] = [
        {
            'creator_id': 'openai', 'model_id': 'gpt-5.4', 'display_name': 'GPT-5.4',
            'capabilities': ['text', 'vision'], 'context_window': 400_000, 'quality_rank': 1,
            'registration_state': 'ready', 'registration_issues': [],
            'list_pricing': {'input': 2.5, 'output': 10, 'currency': 'USD', 'unit': 'per_million_tokens'},
        },
        {
            'creator_id': 'anthropic', 'model_id': 'claude-sonnet-4-5', 'display_name': 'Claude Sonnet 4.5',
            'capabilities': ['text', 'thinking'], 'context_window': 200_000, 'quality_rank': 2,
            'registration_state': 'ready', 'registration_issues': [],
            'list_pricing': {'input': 3, 'output': 15, 'currency': 'USD', 'unit': 'per_million_tokens'},
        },
    ]
    routing['providers'] = [
        {'provider_id': 'oauth_codex', 'name': 'Codex 订阅', 'scope': 'owner', 'brand': 'openai'},
        {'provider_id': 'sub_credit_codex', 'name': 'Codex API 增金', 'scope': 'owner', 'brand': 'openai'},
        {'provider_id': 'openrouter', 'name': 'OpenRouter', 'scope': 'owner', 'brand': 'openrouter'},
    ]
    routing['provider_accesses'] = [
        {'provider_access_id': 'acc_codex', 'provider_id': 'oauth_codex', 'display_name': 'Codex 订阅', 'enabled': True, 'quota_policy': {}},
        {'provider_access_id': 'acc_credit', 'provider_id': 'sub_credit_codex', 'display_name': 'Codex · OpenAI API 增金', 'enabled': True, 'quota_policy': {}},
        {'provider_access_id': 'acc_or', 'provider_id': 'openrouter', 'display_name': 'OpenRouter', 'enabled': True, 'quota_policy': {}},
    ]
    routing['connections'] = [
        {'connection_id': 'c_codex', 'provider_access_id': 'acc_codex', 'base_url': 'https://chatgpt.com/backend-api/codex', 'protocol': 'openai_responses', 'enabled': True, 'priority': 100, 'extra_headers': {}},
        {'connection_id': 'c_credit', 'provider_access_id': 'acc_credit', 'base_url': 'https://api.openai.com/v1', 'protocol': 'openai_responses', 'enabled': True, 'priority': 100, 'extra_headers': {}},
        {'connection_id': 'c_or', 'provider_access_id': 'acc_or', 'base_url': 'https://openrouter.ai/api/v1', 'protocol': 'openai', 'enabled': True, 'priority': 100, 'extra_headers': {}},
    ]
    routing['credentials'] = [
        {'credential_id': 'cr_codex', 'provider_access_id': 'acc_codex', 'kind': 'oauth', 'secret_reference': 'sec_1', 'key_hint': '', 'enabled': True, 'authorization': {'connection_ids': ['c_codex'], 'models': []}, 'quota_policy': {}},
        {'credential_id': 'cr_credit', 'provider_access_id': 'acc_credit', 'kind': 'api_key', 'secret_reference': 'sec_2', 'key_hint': 'sk-p…9999', 'enabled': True, 'authorization': {'connection_ids': ['c_credit'], 'models': []}, 'quota_policy': {}},
        {'credential_id': 'cr_or', 'provider_access_id': 'acc_or', 'kind': 'api_key', 'secret_reference': 'sec_3', 'key_hint': 'sk-o…1111', 'enabled': True, 'authorization': {'connection_ids': ['c_or'], 'models': []}, 'quota_policy': {}},
    ]

    def ok(route, data):
        return route.fulfill(json={'data': data, 'meta': {}})

    def intercept(route):
        parsed = urlparse(route.request.url)
        if parsed.netloc != origin:
            return route.abort()
        if parsed.path == '/api/v4/model-routing':
            return route.fulfill(json={'ok': True, 'revision': 1, 'model_routing': routing})
        if parsed.path == '/api/v4/model-intelligence/aa':
            return route.fulfill(json={'ok': True, 'aa': {
                'status': 'ok', 'index_version': 5, 'source': 'Artificial Analysis',
                'source_url': 'https://artificialanalysis.ai/', 'fetched_at': 1.0,
                'key_source': 'env', 'key_hint': '••••',
                'scores': {
                    'openai::gpt-5.4': {'intelligence': 61.2, 'coding': 64.0, 'agentic': 62.5, 'math': None, 'aa_name': 'GPT-5.4', 'aa_slug': 'gpt-5-4'},
                    'anthropic::claude-sonnet-4-5': {'intelligence': 58.8, 'coding': 62.1, 'agentic': 60.4, 'math': None, 'aa_name': 'Claude Sonnet 4.5', 'aa_slug': 'claude-sonnet-4-5'},
                },
            }})
        if parsed.path == '/api/v4/oauth/subscriptions':
            credits = [a for a in state['accounts'] if a['method'] == 'api_credit']
            return ok(route, {'revision': state['revision'], 'subscriptions': [
                {
                    'provider': 'codex', 'name': 'Codex 订阅', 'brand': 'openai',
                    'method': 'oauth', 'multi_account': True,
                    'connected': True, 'account_count': 1, 'ready_account_count': 1,
                    'default_account_id': 'oa_' + '1' * 32, 'model_count': 12,
                    'key_console_url': '', 'terms_url': '',
                    'api_credit': {
                        'supported': True, 'provider_id': 'sub_credit_codex',
                        'label': 'OpenAI API', 'default_base_url': 'https://api.openai.com/v1',
                        'protocol': 'openai_responses',
                        'key_console_url': 'https://platform.openai.com/api-keys',
                        'requires_custom_base_url': False,
                        'configured_base_url': credits[0]['base_url'] if credits else '',
                        'connected': bool(credits), 'account_count': len(credits),
                        'ready_account_count': len(credits), 'model_count': 8 if credits else 0,
                    },
                },
                {
                    'provider': 'claude', 'name': 'Claude', 'brand': 'claude',
                    'method': 'oauth', 'multi_account': False,
                    'connected': False, 'account_count': 0, 'ready_account_count': 0,
                    'default_account_id': None, 'model_count': 0,
                    'key_console_url': '', 'terms_url': '',
                    'api_credit': {
                        'supported': True, 'provider_id': 'sub_credit_claude',
                        'label': 'Anthropic API', 'default_base_url': 'https://api.anthropic.com/v1',
                        'protocol': 'anthropic_messages',
                        'key_console_url': 'https://console.anthropic.com/settings/keys',
                        'requires_custom_base_url': False, 'configured_base_url': '',
                        'connected': False, 'account_count': 0, 'ready_account_count': 0, 'model_count': 0,
                    },
                },
            ]})
        if parsed.path == '/api/v4/oauth/status':
            return ok(route, {
                'claude': {'status': 'not_started'},
                'codex': {'authenticated': True, 'provider_ready': True, 'model_count': 12, 'email': 'owner@example.test'},
                'kimi': {'status': 'not_started'},
            })
        if parsed.path == '/api/v4/oauth/accounts':
            provider = parse_qs(parsed.query).get('provider', ['codex'])[0]
            if provider == 'codex':
                return ok(route, {
                    'provider': 'codex', 'revision': state['revision'],
                    'default_account_id': 'oa_' + '1' * 32,
                    'accounts': list(state['accounts']),
                })
            return ok(route, {'provider': provider, 'revision': state['revision'],
                              'default_account_id': None, 'accounts': []})
        if parsed.path == '/api/v4/oauth/accounts/commands':
            body = route.request.post_data_json
            state['commands'].append(body)
            if body.get('action') == 'add' and body.get('method') == 'api_credit':
                state['revision'] += 1
                acct = {
                    'account_id': 'oa_' + 'c' * 32,
                    'alias': body.get('alias') or '每月增金',
                    'status': 'authorized',
                    'method': 'api_credit',
                    'credential_id': 'cred_credit_1',
                    'is_default': True,
                    'key_hint': 'sk-b…8888',
                    'expires_at': 0,
                    'base_url': body.get('base_url') or 'https://api.openai.com/v1',
                }
                state['accounts'].append(acct)
                return ok(route, {'account_id': acct['account_id'], 'revision': state['revision']})
            if body.get('action') == 'remove':
                state['revision'] += 1
                state['accounts'] = [a for a in state['accounts'] if a['account_id'] != body['account_id']]
                return ok(route, {'revision': state['revision']})
            state['revision'] += 1
            return ok(route, {'revision': state['revision']})
        if parsed.path in ('/api/v4/oauth/usage', '/api/v4/oauth/usage/quotas'):
            return ok(route, {'source': 'local_record', 'providers': {}, 'plans': {}, 'status': 'ok', 'planQuotas': {}})
        if parsed.path == '/api/v4/oauth/antigravity':
            return ok(route, {'state': 'login_required'})
        if parsed.path == '/api/v4/providers/catpaw/local-import':
            return ok(route, {'available': False, 'connected': False})
        if parsed.path == '/api/v4/update/check':
            return route.fulfill(json={'update_available': False})
        return route.continue_()

    context.route('**/*', intercept)
    try:
        page = context.new_page()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        modal = page.locator('#settingsModal .settings-panel')

        # 1. Subscription Login -> Codex detail -> Add companion API credit.
        page.locator('.settings-tab[data-tab="oauth"]').click()
        codex_tile = page.locator('#oauthSubscriptionOverview [aria-controls="oauthDetailCodex"]')
        expect(codex_tile).to_be_visible()
        codex_tile.click()

        credit_card = page.locator('#oauthCodexCredit .oauth-credit-card')
        expect(credit_card).to_be_visible()
        expect(credit_card).to_contain_text('API 增金')
        expect(credit_card).to_contain_text('OpenAI API')
        credit_card.locator('.oauth-credit-add-btn').click()

        form = credit_card.locator('.oauth-credit-form')
        form.locator('input[type="password"]').fill('sk-bonus-key-8888')
        form.locator('input[type="text"]').fill('每月增金')
        form.locator('button[type="submit"]').click()

        expect(credit_card.locator('.oauth-credit-row')).to_have_count(1)
        expect(credit_card).to_contain_text('每月增金')
        expect(credit_card).to_contain_text('api.openai.com')
        modal.screenshot(path=tmp_path / 'ui-subscription-credit-detail.png')

        # Back to overview -> "+ API 增金" chip appears on Codex tile.
        page.locator('#oauthSubscriptionBack button').click()
        expect(codex_tile.locator('.oauth-tile-credit-badge')).to_be_visible()
        modal.screenshot(path=tmp_path / 'ui-subscription-overview.png')

        # 2. Providers tab -> Filter bar, source badges, custom provider dialog, and jump link.
        page.locator('.settings-tab[data-tab="api"]').click()
        filter_bar = page.locator('#stgProviderList .stg-provider-filter-bar')
        expect(filter_bar).to_be_visible()
        expect(page.locator('.stg-provider-card-v2')).to_have_count(3)
        expect(page.locator('.stg-provider-card-v2[data-provider-id="sub_credit_codex"] .stg-badge-credit')).to_have_text('API 增金')
        expect(page.locator('.stg-provider-card-v2[data-provider-id="oauth_codex"] .stg-badge-sub')).to_have_text('订阅')
        modal.screenshot(path=tmp_path / 'ui-providers-all.png')

        # Filter to API 增金 only.
        filter_bar.get_by_role('button', name='API 增金').click()
        expect(page.locator('.stg-provider-card-v2')).to_have_count(1)
        expect(page.locator('.stg-provider-card-v2[data-provider-id="sub_credit_codex"]')).to_be_visible()

        # Open custom provider modal (replaces window.prompt!).
        page.locator('#settingsTab_api [data-tofu-action="addProvider()"]').click()
        dialog = page.locator('dialog.stg-custom-provider-dialog')
        expect(dialog).to_be_visible()
        expect(dialog.locator('input[type="url"]')).to_be_visible()
        expect(dialog.locator('input[type="password"]')).to_be_visible()
        dialog.get_by_role('button', name='取消').click()
        expect(dialog).to_have_count(0)

        # Jump from sub_credit_codex directly to Subscription Login -> Codex detail!
        credit_provider = page.locator('.stg-provider-card-v2[data-provider-id="sub_credit_codex"]')
        credit_provider.locator(':scope > summary').click()
        credit_provider.locator('.stg-provider-sub-link').click()
        expect(page.locator('#oauthDetailCodex')).to_be_visible()

        # 3. Models tab -> Unified warm paper styling & side-by-side top strip.
        page.locator('.settings-tab[data-tab="models"]').click()
        expect(page.locator('#stgModelCatalog .stg-mc-top-strip')).to_be_visible()
        expect(page.locator('#stgModelCatalog .stg-mc-vendor-tile')).to_have_count(2)
        modal.screenshot(path=tmp_path / 'ui-models-tofu.png')

        # Switch to Dark theme and verify Models + Providers + Subscriptions stay legible!
        page.evaluate("document.documentElement.setAttribute('data-theme', 'dark')")
        modal.screenshot(path=tmp_path / 'ui-models-dark.png')
        page.locator('.settings-tab[data-tab="oauth"]').click()
        modal.screenshot(path=tmp_path / 'ui-subscription-dark.png')
    finally:
        context.close()
