"""The served subscription directory reveals only the selected provider's detail."""
import re
from datetime import datetime, timezone
from urllib.parse import parse_qs, urlparse

import pytest

pytestmark = pytest.mark.visual


@pytest.mark.parametrize('width', [390, 1280])
def test_subscription_directory(browser, live_server, tmp_path, width):
    from playwright.sync_api import expect

    context = browser.new_context(viewport={'width': width, 'height': 980}, service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','en');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    origin = urlparse(live_server).netloc
    inventory_reads = []
    selected_tier = None

    def tier(name, amount, unit='plan', source='https://opencode.ai/docs/console/go/'):
        return {'name': name, 'amount': amount, 'currency': 'USD', 'period': 'month',
                'unit': unit, 'amountUsd': amount, 'sourceUrl': source,
                'checkedAt': '2026-11-25'}

    opencode_tiers = [tier('Go', 10), tier('Go Plus', 40), tier('Go Teams', 20, 'member')]

    def success(route, data):
        return route.fulfill(json={'data': data, 'meta': {}})

    def intercept(route):
        nonlocal selected_tier
        parsed = urlparse(route.request.url)
        if parsed.netloc != origin:
            return route.abort()
        if parsed.path == '/api/v4/oauth/subscriptions':
            return success(route, {'revision': 7, 'subscriptions': [
                {'provider': 'bailian_coding_plan', 'name': 'Bailian Coding Plan',
                 'brand': 'qwen', 'method': 'plan_key', 'multi_account': True,
                 'connected': False, 'account_count': 0, 'ready_account_count': 0,
                 'default_account_id': None, 'model_count': 0,
                 'key_console_url': 'https://console.example.test/bailian',
                 'terms_url': 'https://docs.example.test/bailian'},
                {'provider': 'minimax_mplan', 'name': 'MiniMax Coding Plan',
                 'brand': 'minimax', 'method': 'plan_key', 'multi_account': True,
                 'connected': False, 'account_count': 0, 'ready_account_count': 0,
                 'default_account_id': None, 'model_count': 0,
                 'key_console_url': '', 'terms_url': ''},
                {'provider': 'opencode_go', 'name': 'OpenCode Go',
                 'brand': 'opencode', 'method': 'plan_key', 'multi_account': True,
                 'connected': True, 'account_count': 2, 'ready_account_count': 2,
                 'default_account_id': None, 'model_count': 27,
                 'key_console_url': 'https://console.example.test/opencode',
                 'terms_url': ''},
            ]})
        if parsed.path == '/api/v4/oauth/status':
            return success(route, {
                'claude': {'status': 'not_started'},
                'codex': {'authenticated': True, 'provider_ready': True, 'model_count': 13,
                          'email': 'work@example.test', 'quota': {'source': 'usage_api', 'age_seconds': 0,
                              'primary': {'remaining_percent': 80, 'window_minutes': 10080}}},
                'kimi': {'authenticated': True, 'model_count': 3},
            })
        if parsed.path == '/api/v4/oauth/accounts':
            inventory_reads.append(route.request.method)
            provider = parse_qs(parsed.query).get('provider', ['codex'])[0]
            if provider != 'codex':
                return success(route, {'provider': provider, 'revision': 3,
                                       'default_account_id': None, 'accounts': []})
            return success(route, {'provider': 'codex', 'revision': 7, 'default_account_id': 'work', 'accounts': [
                {'account_id': 'work', 'alias': 'Work', 'status': 'authorized',
                 'method': 'oauth', 'credential_id': '', 'is_default': True,
                 'key_hint': '', 'expires_at': 1_900_000_000},
                {'account_id': 'personal', 'alias': 'Personal', 'status': 'needs_reauth',
                 'method': 'oauth', 'credential_id': '', 'is_default': False,
                 'key_hint': '', 'expires_at': 0},
            ]})
        if parsed.path == '/api/v4/oauth/accounts/commands':
            body = route.request.post_data_json
            if body.get('action') == 'select_tier':
                selected_tier = body.get('tier')
            elif body.get('action') == 'clear_tier':
                selected_tier = None
            return success(route, {'revision': 8 if selected_tier else 7})
        if parsed.path == '/api/v4/oauth/usage/quotas':
            return success(route, {
                'status': 'ok', 'readAt': 1_764_000_000,
                'planQuotas': {'opencode_go': {
                    'source': 'provider_api', 'status': 'ok', 'captured_at': 1_764_000_000,
                    'accounts': {
                        'oa_' + 'a' * 32: {'source': 'provider_api', 'status': 'ok', 'captured_at': 1_764_000_000,
                            'windows': [{'name': 'monthly', 'used_percent': 62, 'remaining_percent': 38}]},
                        'oa_' + 'b' * 32: {'source': 'provider_api', 'status': 'ok', 'captured_at': 1_764_000_000,
                            'windows': [{'name': 'monthly', 'used_percent': 40, 'remaining_percent': 60}]},
                    }}}})
        if parsed.path == '/api/v4/oauth/usage':
            day = {'requests': 3, 'tokens': 1_234_567, 'costUsd': 12.34}
            login = {'requests': 3, 'tokens': 1_234_567, 'costUsd': 12.34, 'pricedRequests': 3,
                     'firstUsedAtMs': 1_762_000_000_000, 'lastUsedAtMs': 1_764_000_000_000,
                     'days': {datetime.now(timezone.utc).date().isoformat(): day}}
            return success(route, {'source': 'local_record',
                                   'providers': {'claude': login, 'codex': login},
                                   'plans': {'bailian_coding_plan': login,
                                             'opencode_go': login},
                                   'subscriptionPricing': {
                                       'exchangeRate': {'usdToCny': 7.0, 'source': 'api', 'updatedAt': 1_764_000_000_000},
                                       'revision': 8 if selected_tier else 7,
                                       'providers': {
                                           'claude': {'status': 'known', 'accountCount': 1,
                                               'selectionSource': 'published',
                                               'monthlyPriceUsd': 20.0, 'selected': {'name': 'Pro', 'amount': 20, 'currency': 'USD', 'period': 'month', 'unit': 'plan', 'amountUsd': 20.0, 'sourceUrl': 'https://www.anthropic.com/pricing', 'checkedAt': '2026-11-25'},
                                               'tiers': [{'name': 'Pro', 'amount': 20, 'currency': 'USD', 'period': 'month', 'unit': 'plan', 'amountUsd': 20.0, 'sourceUrl': 'https://www.anthropic.com/pricing', 'checkedAt': '2026-11-25'}]},
                                           'codex': {'status': 'known', 'accountCount': 1,
                                               'selectionSource': 'published',
                                               'monthlyPriceUsd': 20.0, 'selected': {'name': 'Plus', 'amount': 20, 'currency': 'USD', 'period': 'month', 'unit': 'plan', 'amountUsd': 20.0, 'sourceUrl': 'https://help.openai.com/en/articles/6950777-what-is-chatgpt-plus', 'checkedAt': '2026-11-25'},
                                               'tiers': [{'name': 'Plus', 'amount': 20, 'currency': 'USD', 'period': 'month', 'unit': 'plan', 'amountUsd': 20.0, 'sourceUrl': 'https://help.openai.com/en/articles/6950777-what-is-chatgpt-plus', 'checkedAt': '2026-11-25'}]},
                                           'bailian_coding_plan': {'status': 'known', 'accountCount': 0,
                                               'selectionSource': 'published', 'missing': 'account_not_connected', 'selected': {'name': 'Pro', 'amount': 200, 'currency': 'CNY', 'period': 'month', 'unit': 'plan', 'amountUsd': 28.571429, 'sourceUrl': 'https://help.aliyun.com/zh/model-studio/coding-plan', 'checkedAt': '2026-11-25'},
                                               'tiers': [{'name': 'Pro', 'amount': 200, 'currency': 'CNY', 'period': 'month', 'unit': 'plan', 'amountUsd': 28.571429, 'sourceUrl': 'https://help.aliyun.com/zh/model-studio/coding-plan', 'checkedAt': '2026-11-25'}]},
                                           'opencode_go': ({
                                               'status': 'known', 'accountCount': 2,
                                               'selectionSource': 'owner',
                                               'monthlyPriceUsd': next(tier for tier in opencode_tiers if tier['name'] == selected_tier)['amountUsd'] * 2,
                                               'selected': next(tier for tier in opencode_tiers if tier['name'] == selected_tier),
                                               'tiers': opencode_tiers,
                                           } if selected_tier else {
                                               'status': 'ambiguous', 'accountCount': 2,
                                               'missing': 'tier_unknown', 'tiers': opencode_tiers}),
                                       }},
                                   'window': {'fromMs': 1_762_000_000_000, 'toMs': 1_764_000_000_000},
                                   'conversationsScanned': 2, 'truncated': False})
        if parsed.path == '/api/v4/oauth/antigravity':
            return success(route, {'state': 'missing_cli'})
        if parsed.path == '/api/v4/providers/catpaw/local-import':
            return success(route, {'available': True, 'connected': True, 'model_count': 51})
        if parsed.path == '/api/v4/providers/templates':
            return success(route, {'items': [
                {'key': 'bailian_coding_plan', 'name': 'Bailian Coding Plan', 'brand': 'qwen', 'category': 'subscription'},
                {'key': 'minimax_plan', 'name': 'MiniMax Coding Plan', 'brand': 'minimax', 'category': 'subscription'},
                {'key': 'usage_based', 'name': 'Pay as you go', 'brand': 'openai', 'category': 'official'},
            ]})
        if parsed.path.startswith(('/api/v4/oauth/', '/api/oauth/')):
            return route.abort()
        return route.continue_()

    context.route('**/*', intercept)
    try:
        page = context.new_page()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        if width == 390:
            page.get_by_role('button', name='Toggle sidebar').click()
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        tab = page.locator('.settings-tab[data-tab="oauth"]')
        tab.click()
        modal = page.locator('#settingsModal .settings-panel')
        overview = page.locator('#oauthSubscriptionOverview')
        detail = page.locator('#oauthSubscriptionDetail')
        back = page.locator('#oauthSubscriptionBack button')
        chatgpt = overview.locator('.oauth-subscription-tile[aria-controls="oauthDetailCodex"]')
        plan = overview.locator('.oauth-subscription-tile[aria-controls="oauthPlanDetail-bailian_coding_plan"]')
        expect(chatgpt).to_contain_text('13')
        expect(overview.get_by_role('button', name='CatPaw (Credit Hub)')).to_contain_text('51')
        expect(overview.get_by_role('button', name='Antigravity')).to_contain_text('CLI not installed')
        expect(overview.get_by_role('button', name='Kimi Code')).to_contain_text('3')
        expect(overview.get_by_role('button', name='Claude')).to_be_visible()
        expect(overview.get_by_role('button', name='Claude')).to_contain_text('$12.34')
        expect(plan).to_be_visible()
        expect(plan).to_contain_text('$12.34')
        value = overview.locator('#oauthSubscriptionValue')
        expect(value).to_be_visible()
        ranked = value.locator('#oauthSubscriptionValueRanked .oauth-value-row')
        expect(ranked).to_have_count(2)
        assert ranked.nth(0).get_attribute('data-provider') == 'claude'
        assert ranked.nth(1).get_attribute('data-provider') == 'codex'
        expect(ranked.nth(0)).to_contain_text('$16.20')
        expect(ranked.nth(1)).to_contain_text('$16.20')
        expect(ranked.nth(0)).to_contain_text('Effective unit cost')
        unranked = value.locator('#oauthSubscriptionValueUnrankedList .oauth-value-row')
        assert unranked.count() >= 2
        opencode = unranked.filter(has_text='OpenCode Go')
        expect(opencode).to_contain_text('62%')
        expect(opencode.get_by_text(re.compile(r'^Official tiers:'))).to_be_hidden()
        expect(opencode.locator('select')).to_be_hidden()
        expect(ranked.nth(0).locator('.oauth-value-source a')).to_be_hidden()
        expect(overview.locator('.oauth-usage-chart')).to_have_count(0)
        value.screenshot(path=tmp_path / f'subscriptions-value-section-{width}.png')
        opencode.locator('summary').press('Enter')
        expect(opencode.get_by_text(re.compile(r'^Official tiers:'))).to_be_visible()
        expect(opencode).to_contain_text('$16.20/1M tokens')
        expect(opencode).to_contain_text('$64.80/1M tokens')
        expect(value).to_contain_text('No connected account')
        assert value.evaluate('(node) => node.scrollWidth <= node.clientWidth')
        opencode.screenshot(path=tmp_path / f'subscriptions-value-opencode-{width}.png')
        value.screenshot(path=tmp_path / f'subscriptions-value-before-tier-{width}.png')
        opencode.locator('select.oauth-value-tier-select').select_option('Go Plus')
        expect(value.locator('#oauthSubscriptionValueRanked .oauth-value-row')).to_have_count(3)
        ranked_opencode = value.locator('#oauthSubscriptionValueRanked [data-provider="opencode_go"]')
        expect(ranked_opencode).to_be_visible()
        expect(ranked_opencode).to_contain_text('Go Plus')
        expect(ranked_opencode.locator('summary')).to_contain_text('$64.80/1M tokens')
        expect(ranked_opencode.get_by_role('link', name='Official page checked 2026-11-25')).to_be_visible()
        value.screenshot(path=tmp_path / f'subscriptions-value-after-tier-{width}.png')
        ranked_opencode.locator('.oauth-value-tier-clear').click()
        expect(value.locator('#oauthSubscriptionValueRanked .oauth-value-row')).to_have_count(2)
        expect(value.locator('#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')).to_be_visible()
        modal.screenshot(path=tmp_path / f'subscriptions-value-{width}.png')
        expect(overview.get_by_role('button', name='Pay as you go')).to_have_count(0)
        expect(overview).not_to_contain_text('work@example.test')
        expect(detail).to_be_hidden()
        assert inventory_reads == []
        assert overview.evaluate('(node) => node.scrollWidth <= node.clientWidth')
        modal.screenshot(path=tmp_path / f'subscriptions-overview-{width}.png')

        chatgpt.press('Enter')
        heading = detail.get_by_role('heading', name='Codex subscription', exact=True)
        expect(heading).to_be_focused()
        assert heading.evaluate("node => node.clientHeight <= Math.ceil(parseFloat(getComputedStyle(node).lineHeight))")
        expect(detail.get_by_text('work@example.test')).to_be_visible()
        expect(detail.get_by_text('80%', exact=False)).to_be_visible()
        expect(detail.get_by_text('Personal', exact=True)).to_be_visible()
        expect(detail.locator('#oauthCodexCard').get_by_text('Usage (local record)')).to_be_visible()
        assert detail.locator('#oauthCodexCard svg.oauth-usage-chart rect').count() == 14
        codex_usage = detail.locator('#oauthCodexCard .oauth-usage')
        # Display values, units and labels are unchanged by the presentation work.
        expect(codex_usage.locator('.oauth-usage-value')).to_have_text(['$12.34', '1.2M', '3'])
        expect(codex_usage.locator('.oauth-usage-label')).to_have_text(
            ['API-price equivalent', 'Tokens', 'Requests'])
        expect(codex_usage.locator('.oauth-usage-axis span')).to_have_count(2)
        expect(codex_usage.locator('.oauth-usage-notes .oauth-usage-note')).to_have_count(3)
        layout = codex_usage.evaluate("""node => {
          const boxes = [...node.querySelectorAll('.oauth-usage-stat .oauth-usage-value')]
            .map(el => el.getBoundingClientRect());
          const unit = node.querySelector('.oauth-usage-value .oauth-usage-unit');
          const value = node.querySelector('.oauth-usage-value');
          const chart = node.querySelector('.oauth-usage-chart').getBoundingClientRect();
          return {
            topSpread: Math.max(...boxes.map(box => box.top)) - Math.min(...boxes.map(box => box.top)),
            unitSize: parseFloat(getComputedStyle(unit).fontSize),
            valueSize: parseFloat(getComputedStyle(value).fontSize),
            chartRatio: chart.width / chart.height,
            overflow: node.scrollWidth - node.clientWidth,
          };
        }""")
        assert layout['topSpread'] <= 1, layout
        assert layout['unitSize'] < layout['valueSize'], layout
        assert layout['chartRatio'] >= 4, layout
        assert layout['overflow'] <= 0, layout
        expect(detail.get_by_role('heading', name='Claude')).to_have_count(0)
        expect(overview).to_be_hidden()
        assert inventory_reads == ['GET']
        assert detail.evaluate('(node) => node.scrollWidth <= node.clientWidth')
        modal.screenshot(path=tmp_path / f'subscriptions-chatgpt-{width}.png')
        back.click()
        expect(chatgpt).to_be_focused()

        plan.click()
        expect(detail.get_by_role('heading', name='Bailian Coding Plan')).to_be_focused()
        expect(detail.locator('input[type="password"]:visible')).to_have_count(0)
        expect(detail.get_by_role('button', name='Add account')).to_be_visible()
        detail.get_by_role('button', name='Add account').click()
        expect(detail.locator('input[type="password"]:visible')).to_have_count(1)
        expect(detail.get_by_role('heading', name='MiniMax Coding Plan')).to_have_count(0)
        expect(detail.get_by_text('Personal', exact=True)).to_have_count(0)
        assert inventory_reads == ['GET', 'GET']
        back.click()
        expect(plan).to_be_focused()
        plan.click()
        page.locator('.settings-tab[data-tab="general"]').click()
        tab.click()
        expect(overview).to_be_visible()
        expect(detail).to_be_hidden()
    finally:
        context.close()
