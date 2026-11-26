"""Opening a subscription paints the local record before the provider meters.

The synthetic provider-meter read is held open, so the first phase proves the
record, ranking and account inventory never wait for a vendor call; the second
phase proves the held reading replaces the explicit loading state.
"""
import time
from datetime import datetime, timezone
from urllib.parse import parse_qs, urlparse

import pytest

pytestmark = pytest.mark.visual

ACCOUNT_A = 'oa_' + 'a' * 32
ACCOUNT_B = 'oa_' + 'b' * 32


def _login():
    day = {'requests': 3, 'tokens': 1_234_567, 'costUsd': 12.34}
    return {'requests': 3, 'tokens': 1_234_567, 'costUsd': 12.34, 'pricedRequests': 3,
            'firstUsedAtMs': 1_762_000_000_000, 'lastUsedAtMs': 1_764_000_000_000,
            'days': {datetime.now(timezone.utc).date().isoformat(): day}}


def _tier(name, amount):
    return {'name': name, 'amount': amount, 'currency': 'USD', 'period': 'month',
            'unit': 'plan', 'amountUsd': amount,
            'sourceUrl': 'https://opencode.ai/docs/console/go/',
            'checkedAt': '2026-11-25'}


def _usage():
    login = _login()
    return {'source': 'local_record',
            'providers': {'claude': login},
            'plans': {'opencode_go': login},
            'subscriptionPricing': {
                'exchangeRate': {'usdToCny': 7.0, 'source': 'api', 'updatedAt': 1_764_000_000_000},
                'revision': 7,
                'providers': {
                    'claude': {'status': 'known', 'accountCount': 1,
                               'selectionSource': 'published', 'monthlyPriceUsd': 20.0,
                               'selected': _tier('Pro', 20),
                               'tiers': [_tier('Pro', 20)]},
                    'opencode_go': {'status': 'ambiguous', 'accountCount': 2,
                                    'missing': 'tier_unknown',
                                    'tiers': [_tier('Go', 10), _tier('Go Plus', 40)]},
                }},
            'window': {'fromMs': 1_762_000_000_000, 'toMs': 1_764_000_000_000},
            'conversationsScanned': 2, 'truncated': False}


def _quota():
    return {'status': 'ok', 'readAt': 1_764_000_000,
            'planQuotas': {'opencode_go': {
                'source': 'provider_api', 'status': 'ok', 'captured_at': 1_764_000_000,
                'accounts': {
                    ACCOUNT_A: {'source': 'provider_api', 'status': 'ok',
                                'captured_at': 1_764_000_000,
                                'windows': [{'name': 'monthly', 'used_percent': 62,
                                             'remaining_percent': 38}]},
                    ACCOUNT_B: {'source': 'provider_api', 'status': 'ok',
                                'captured_at': 1_764_000_000,
                                'windows': [{'name': 'monthly', 'used_percent': 40,
                                             'remaining_percent': 60}]},
                }}}}


def _inventory(provider):
    return {'provider': provider, 'revision': 3, 'default_account_id': ACCOUNT_A,
            'accounts': [
                {'account_id': ACCOUNT_A, 'alias': 'Work', 'status': 'authorized',
                 'method': 'api_key', 'credential_id': 'cred-a', 'is_default': True,
                 'key_hint': '****a', 'expires_at': 0},
                {'account_id': ACCOUNT_B, 'alias': 'Personal', 'status': 'authorized',
                 'method': 'api_key', 'credential_id': 'cred-b', 'is_default': False,
                 'key_hint': '****b', 'expires_at': 0},
            ]}


def _directory():
    return {'revision': 7, 'subscriptions': [
        {'provider': 'bailian_coding_plan', 'name': 'Bailian Coding Plan',
         'brand': 'qwen', 'method': 'plan_key', 'multi_account': True,
         'connected': False, 'account_count': 0, 'ready_account_count': 0,
         'default_account_id': None, 'model_count': 0,
         'key_console_url': '', 'terms_url': ''},
        {'provider': 'opencode_go', 'name': 'OpenCode Go', 'brand': 'opencode',
         'method': 'plan_key', 'multi_account': True, 'connected': True,
         'account_count': 2, 'ready_account_count': 2,
         'default_account_id': ACCOUNT_A, 'model_count': 27,
         'key_console_url': '', 'terms_url': ''},
    ]}


def _intercept(route, origin, held):
    parsed = urlparse(route.request.url)
    if parsed.netloc != origin:
        return route.abort()

    def success(data):
        return route.fulfill(json={'data': data, 'meta': {}})

    if parsed.path == '/api/v4/oauth/subscriptions':
        return success(_directory())
    if parsed.path == '/api/v4/oauth/status':
        return success({'claude': {'status': 'not_started'},
                        'codex': {'authenticated': False},
                        'kimi': {'authenticated': False}})
    if parsed.path == '/api/v4/oauth/accounts':
        provider = parse_qs(parsed.query).get('provider', [''])[0]
        return success(_inventory(provider))
    if parsed.path == '/api/v4/oauth/usage/quotas':
        held.append(route)
        return None
    if parsed.path == '/api/v4/oauth/usage':
        return success(_usage())
    if parsed.path == '/api/v4/oauth/antigravity':
        return success({'state': 'missing_cli'})
    if parsed.path == '/api/v4/providers/catpaw/local-import':
        return success({'available': False, 'connected': False, 'model_count': 0})
    if parsed.path == '/api/v4/providers/templates':
        return success({'items': []})
    if parsed.path == '/api/v4/update/check':
        return route.abort()
    if parsed.path.startswith(('/api/v4/oauth/', '/api/oauth/')):
        return route.abort()
    return route.continue_()


@pytest.mark.parametrize('width', [390, 1280])
def test_progressive_subscription_open(browser, live_server, tmp_path, width):
    from playwright.sync_api import expect

    context = browser.new_context(viewport={'width': width, 'height': 980},
                                  service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','en');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    origin = urlparse(live_server).netloc
    held = []
    context.route('**/*', lambda route: _intercept(route, origin, held))
    try:
        page = context.new_page()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        if width == 390:
            page.get_by_role('button', name='Toggle sidebar').click()
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        overview = page.locator('#oauthSubscriptionOverview')
        started = time.monotonic()
        page.locator('.settings-tab[data-tab="oauth"]').click()
        tile = overview.locator('.oauth-subscription-tile[aria-controls="oauthPlanDetail-opencode_go"]')
        expect(tile).to_contain_text('$12.34', timeout=10_000)
        local_elapsed = time.monotonic() - started
        value = overview.locator('#oauthSubscriptionValue')
        expect(value).to_be_visible(timeout=10_000)
        value_elapsed = time.monotonic() - started
        opencode = value.locator('#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')
        expect(opencode).to_contain_text('Reading')
        expect(opencode).not_to_contain_text('62%')
        status = value.locator('#oauthSubscriptionValueStatus')
        expect(status).to_be_visible()
        expect(status).to_contain_text('Reading provider quota')
        value.screenshot(path=tmp_path / f'value-loading-{width}.png')

        clicked = time.monotonic()
        tile.click()
        detail = page.locator('#oauthSubscriptionDetail')
        panel = detail.locator('#oauthPlanDetail-opencode_go')
        expect(panel.get_by_role('heading', name='OpenCode Go')).to_be_visible(timeout=10_000)
        rows = panel.get_by_role('listitem')
        expect(rows).to_have_count(2, timeout=10_000)
        expect(rows.first).to_contain_text('Work')
        expect(panel.locator('.oauth-quota-pending[data-quota-state="loading"]')).to_have_count(2)
        detail_elapsed = time.monotonic() - clicked

        assert held, 'the provider-meter read was not held'
        arrived = time.monotonic()
        held.pop().fulfill(json={'data': _quota(), 'meta': {}})
        expect(opencode).to_contain_text('62%', timeout=10_000)
        quota_elapsed = time.monotonic() - arrived
        expect(panel.locator('.oauth-quota-row')).to_have_count(2)
        expect(panel.locator('.oauth-quota-pending[data-quota-state="loading"]')).to_have_count(0)
        detail.locator('#oauthSubscriptionBack button').click()
        expect(overview).to_be_visible()
        expect(status).to_be_hidden()
        value.screenshot(path=tmp_path / f'value-loaded-{width}.png')
        print(f'PROGRESSIVE width={width} local={local_elapsed:.3f}s '
              f'value={value_elapsed:.3f}s detail={detail_elapsed:.3f}s '
              f'quota-arrival={quota_elapsed:.3f}s')
    finally:
        context.close()



def test_directory_opens_with_slow_usage_and_status(browser, live_server, tmp_path):
    from playwright.sync_api import expect

    context = browser.new_context(viewport={'width': 390, 'height': 980}, service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','zh');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    origin = urlparse(live_server).netloc
    held = {}

    def intercept(route):
        path = urlparse(route.request.url).path
        if path in {'/api/v4/oauth/usage', '/api/v4/oauth/status'} and urlparse(route.request.url).netloc == origin:
            held[path] = route
            return None
        if path == '/api/v4/oauth/usage/quotas' and urlparse(route.request.url).netloc == origin:
            return route.fulfill(json={'data': _quota(), 'meta': {}})
        return _intercept(route, origin, [])

    context.route('**/*', intercept)
    try:
        page = context.new_page()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="toggleSidebar()"]').first.click()
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        page.locator('.settings-tab[data-tab="oauth"]').click()
        value = page.locator('#oauthSubscriptionValue')
        expect(value).to_be_visible()
        expect(value.locator('#oauthSubscriptionUsageStatus')).to_have_attribute('data-state', 'loading')
        tile = page.locator('.oauth-subscription-tile[aria-controls="oauthPlanDetail-opencode_go"]')
        tile.click()
        expect(page.get_by_role('heading', name='OpenCode Go')).to_be_focused()
        expect(page.get_by_text('Work', exact=True)).to_be_visible()
        expect(page.locator('.oauth-usage-chart')).to_have_count(0)
        held.pop('/api/v4/oauth/usage').fulfill(json={'data': _usage(), 'meta': {}})
        expect(page.locator('#oauthPlanDetail-opencode_go .oauth-usage-chart')).to_be_visible()
        page.locator('#oauthSubscriptionBack button').click()
        expect(tile).to_be_focused()
        expect(value.locator('#oauthSubscriptionUsageStatus')).to_be_hidden()
        expect(value.get_by_role('heading', name='性价比排名')).to_be_visible()
        assert value.evaluate('(node) => node.scrollWidth <= node.clientWidth')
        value.screenshot(path=tmp_path / 'subscription-ranking-zh-390.png')
    finally:
        context.close()


def test_quota_failure_names_reason_and_retries(browser, live_server, tmp_path):
    from playwright.sync_api import expect

    context = browser.new_context(viewport={'width': 1280, 'height': 980},
                                  service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','en');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    origin = urlparse(live_server).netloc
    attempts = []

    def intercept(route):
        parsed = urlparse(route.request.url)
        if parsed.path == '/api/v4/oauth/usage/quotas':
            attempts.append(route.request.url)
            if len(attempts) == 1:
                return route.fulfill(status=503,
                                     json={'type': 'urn:tofu:problem:unavailable',
                                           'title': 'Service unavailable', 'status': 503})
            return route.fulfill(json={'data': _quota(), 'meta': {}})
        return _intercept(route, origin, [])

    context.route('**/*', intercept)
    try:
        page = context.new_page()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        page.locator('.settings-tab[data-tab="oauth"]').click()
        overview = page.locator('#oauthSubscriptionOverview')
        value = overview.locator('#oauthSubscriptionValue')
        expect(value).to_be_visible(timeout=10_000)
        # The local record is painted even though the quota read failed.
        expect(overview.locator('.oauth-subscription-tile[aria-controls="oauthPlanDetail-opencode_go"]'))\
            .to_contain_text('$12.34')
        status = value.locator('#oauthSubscriptionValueStatus')
        expect(status).to_be_visible()
        expect(status).to_contain_text('Provider quota read failed')
        expect(status).to_contain_text('503')
        retry = status.get_by_role('button', name='Retry quota')
        expect(retry).to_be_visible()
        value.screenshot(path=tmp_path / 'value-failed-1280.png')
        retry.click()
        expect(value.locator('#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]'))\
            .to_contain_text('62%', timeout=10_000)
        expect(status).to_be_hidden()
        assert len(attempts) == 2, attempts
    finally:
        context.close()
