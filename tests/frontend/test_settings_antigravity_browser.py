"""Exercise Antigravity's subscription account and its MCP prompt card.

Both surfaces run against intercepted v4 responses, never Google.
"""
from urllib.parse import urlparse

import pytest

pytestmark = pytest.mark.visual

ANTIGRAVITY_PATH = '/api/v4/oauth/antigravity'
LOGIN_PATH = ANTIGRAVITY_PATH + '/login'
VERIFY_PATH = ANTIGRAVITY_PATH + '/verify'
LOGOUT_PATH = ANTIGRAVITY_PATH + '/logout'
MODELS = [
    {'id': 'gemini-4-hydrogen-high', 'name': 'Gemini 4 Hydrogen (High)'},
    {'id': 'claude-sonnet-4-6', 'name': 'Claude Sonnet 4.6 (Thinking)'},
]


def _expect_antigravity_icon(card):
    from playwright.sync_api import expect

    icon = card.locator('.stg-brand-icon svg')
    expect(icon).to_have_count(1)
    expect(icon).to_have_attribute('viewBox', '0 0 24 24')
    # The registry's real Antigravity path, not the generic smiley.
    assert icon.locator('path').first.get_attribute('d').startswith('M21.751')


def test_antigravity_subscription_account_verify_and_logout(browser, live_server):
    from playwright.sync_api import expect

    context = browser.new_context(service_workers='block')
    context.add_init_script("""localStorage.setItem('tofu_ui_lang','en');
        localStorage.setItem('tofu_onboarding_v1_done','1');""")
    page = context.new_page()
    status = 'missing_cli'
    reads, verifies, logins, logouts = [], [], [], []
    browser_login_available = False

    def success(route, data):
        return route.fulfill(json={'data': data, 'meta': {}})

    def handle(route):
        nonlocal status
        request = route.request
        parsed = urlparse(request.url)
        if parsed.netloc != urlparse(live_server).netloc:
            return route.abort()
        if parsed.path == ANTIGRAVITY_PATH + '/install':
            return success(route, {'provider': 'antigravity', 'status': 'failed'})
        if parsed.path == LOGIN_PATH:
            assert request.method == 'POST' and request.post_data is None
            logins.append(True)
            return success(route, {'state': 'ready', 'browser_login_available': True})
        if parsed.path == VERIFY_PATH:
            assert request.method == 'POST' and request.post_data is None
            verifies.append(status)
            if status == 'ready':
                return success(route, {'state': 'ready', 'models': MODELS,
                    'account': {'account_id': 'oa_' + 'a' * 32, 'verified_at': 1_800_000_000},
                    'quota': {'source': 'provider_api', 'status': 'unavailable',
                              'reason': 'cli_usage_only'}})
            return success(route, {'state': status,
                                   'browser_login_available': browser_login_available})
        if parsed.path == LOGOUT_PATH:
            assert request.method == 'POST' and request.post_data is None
            logouts.append(True)
            status = 'login_required'
            return success(route, {'state': 'login_required'})
        if parsed.path != ANTIGRAVITY_PATH:
            return route.continue_()
        if request.method == 'GET':
            reads.append(status)
            return success(route, {'state': status,
                                   'browser_login_available': browser_login_available})
        raise AssertionError('The subscription account card never sends a prompt')

    context.route('**/*', handle)
    try:
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        modal = page.locator('#settingsModal')
        expect(modal).to_be_visible(timeout=20000)
        oauth = page.locator('.settings-tab[data-tab="oauth"]')
        oauth.click()
        tile = modal.get_by_role('button', name='Antigravity', exact=True)
        expect(tile).to_contain_text('CLI not installed')
        tile.click()

        card = modal.get_by_role('region', name='Antigravity')
        badge = card.get_by_role('status')
        refresh = card.get_by_role('button', name='Refresh status')
        connect = card.get_by_role('button', name='Connect Google account')
        disconnect = card.get_by_role('button', name='Disconnect', exact=True)
        _expect_antigravity_icon(card)
        # The old defect: a prompt box on the subscription-login card.
        expect(card.get_by_role('textbox')).to_have_count(0)
        expect(card).not_to_contain_text('Send to Google')

        # A missing CLI is prepared once; the failed attempt stays retryable.
        expect(card.get_by_role('button', name='Retry install')).to_be_visible()
        expect(badge).to_have_text('Antigravity CLI not installed')

        status = 'login_required'
        refresh.click()
        expect(badge).to_have_text('Not logged in')
        expect(connect).not_to_be_visible()
        browser_login_available = True
        refresh.click()
        expect(connect).to_be_visible()
        assert verifies == ['login_required', 'login_required']

        status = 'ready'
        connect.click()
        expect(badge).to_have_text('Ready')
        expect(card).to_contain_text('verified · 2 models available')
        expect(card).to_contain_text('official CLI’s /usage panel')
        expect(disconnect).to_be_visible()
        assert logins == [True]
        assert verifies[-1] == 'ready'

        disconnect.click()
        expect(badge).to_have_text('Not logged in')
        expect(card).to_contain_text('No Google account connected')
        assert logouts == [True]

        # Leaving the tab retires the card; returning mounts a fresh one.
        page.locator('.settings-tab[data-tab="general"]').click()
        expect(card).to_have_count(0)
        oauth.click()
        modal.get_by_role('button', name='Antigravity', exact=True).click()
        expect(modal.get_by_role('region', name='Antigravity')).to_have_count(1)
    finally:
        context.close()


@pytest.mark.parametrize('outcome', ['success', 'failure', 'retired'])
def test_antigravity_auto_install_on_selected_detail(browser, live_server, tmp_path, outcome):
    from playwright.sync_api import expect

    context = browser.new_context(viewport={'width': 1280, 'height': 950}, service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','en');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    page = context.new_page()
    held, calls = [], []
    state = {'installed': False}

    def success(route, data):
        return route.fulfill(json={'data': data, 'meta': {}})

    def handle(route):
        parsed = urlparse(route.request.url)
        if parsed.netloc != urlparse(live_server).netloc:
            return route.abort()
        if parsed.path == ANTIGRAVITY_PATH + '/install':
            calls.append('install')
            assert route.request.method == 'POST' and not route.request.post_data
            held.append(route)
            return None
        if parsed.path in {LOGIN_PATH, VERIFY_PATH, LOGOUT_PATH}:
            raise AssertionError('Installation must not start sign-in, verification or sign-out')
        if parsed.path == ANTIGRAVITY_PATH:
            assert route.request.method == 'GET', 'The directory read is status-only'
            return success(route, {'state': 'login_required' if state['installed'] else 'missing_cli',
                                   'browser_login_available': state['installed']})
        return route.continue_()

    context.route('**/*', handle)
    try:
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        page.locator('.settings-tab[data-tab="oauth"]').click()
        tile = page.get_by_role('button', name='Antigravity', exact=True)
        expect(tile).to_contain_text('not installed')
        assert calls == []
        tile.press('Enter')
        card = page.get_by_role('region', name='Antigravity')
        expect(card.get_by_role('status')).to_have_text('Installing the Antigravity CLI…')
        expect(card.get_by_role('button', name='Refresh status')).to_be_disabled()
        assert calls == ['install']
        if outcome == 'retired':
            page.locator('#settingsModal .settings-close-btn').click()
        state['installed'] = outcome != 'failure'
        held.pop().fulfill(json={'data': {'provider': 'antigravity',
            'status': 'failed' if outcome == 'failure' else 'installed',
            'executable': '/home/demo/.local/bin/agy', 'version': '1.2.3'}, 'meta': {}})
        if outcome == 'retired':
            page.locator('[data-tofu-action="openSettings()"]').first.click()
            page.locator('.settings-tab[data-tab="oauth"]').click()
            page.get_by_role('button', name='Antigravity', exact=True).press('Enter')
            expect(card.get_by_role('button', name='Connect Google account')).to_be_visible()
            expect(card).not_to_contain_text('Installed the Antigravity CLI')
        elif outcome == 'failure':
            expect(card.get_by_role('button', name='Retry install')).to_be_visible()
            expect(card).to_contain_text('Automatic install did not finish')
            card.get_by_role('button', name='Retry install').click()
            expect(card.get_by_role('status')).to_have_text('Installing the Antigravity CLI…')
            assert calls == ['install', 'install']
            state['installed'] = True
            held.pop().fulfill(json={'data': {'provider': 'antigravity', 'status': 'installed',
                'executable': '/home/demo/.local/bin/agy', 'version': '1.2.3'}, 'meta': {}})
            expect(card.get_by_role('button', name='Connect Google account')).to_be_visible()
        else:
            expect(card).to_contain_text('Installed the Antigravity CLI 1.2.3 at /home/demo/.local/bin/agy')
            expect(card.get_by_role('button', name='Connect Google account')).to_be_visible()
            page.locator('#settingsModal .settings-panel').screenshot(path=tmp_path / 'antigravity-installed.png')
            page.locator('#oauthSubscriptionBack button').click()
            tile.click()
            assert calls == ['install']
    finally:
        for route in held:
            route.abort()
        context.close()


def test_antigravity_prompt_capability_lives_in_mcp(browser, live_server):
    from playwright.sync_api import expect

    context = browser.new_context(service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','en');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    page = context.new_page()
    prompts = []
    state = {'value': 'login_required'}

    def success(route, data):
        return route.fulfill(json={'data': data, 'meta': {}})

    def handle(route):
        parsed = urlparse(route.request.url)
        if parsed.netloc != urlparse(live_server).netloc:
            return route.abort()
        if parsed.path == ANTIGRAVITY_PATH and route.request.method == 'GET':
            return success(route, {'state': state['value'], 'browser_login_available': True})
        if parsed.path == VERIFY_PATH and route.request.method == 'POST':
            return success(route, {'state': 'ready', 'models': MODELS,
                'account': {'account_id': 'oa_' + 'a' * 32, 'verified_at': 1_800_000_000},
                'quota': {'source': 'provider_api', 'status': 'unavailable',
                          'reason': 'cli_usage_only'}})
        if parsed.path == ANTIGRAVITY_PATH and route.request.method == 'POST':
            prompts.append(route.request.post_data_json)
            return success(route, {'state': 'ready', 'text': '<strong>Literal</strong> reply'})
        return route.continue_()

    context.route('**/*', handle)
    try:
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        modal = page.locator('#settingsModal')
        expect(modal).to_be_visible(timeout=20000)
        page.locator('.settings-tab[data-tab="mcp"]').click()
        host = page.locator('#settingsTab_mcp #mcpLocalAppAntigravity')
        card = host.get_by_role('region', name='Antigravity prompt')
        expect(card).to_be_visible()
        _expect_antigravity_icon(card)
        expect(card).to_contain_text('Subscription Login → Antigravity')
        expect(card).to_contain_text('agy acp --login')
        prompt = card.get_by_role('textbox', name='Prompt')
        expect(prompt).not_to_be_visible()
        state['value'] = 'ready'
        card.get_by_role('button', name='Refresh status').click()
        expect(prompt).to_be_visible()
        prompt.fill('  one text prompt\nsecond line')
        card.get_by_role('button', name='Send to Google').click()
        expect(card.get_by_text('<strong>Literal</strong> reply', exact=True)).to_be_visible()
        expect(card.locator('strong')).to_have_count(0)
        assert prompts == [{'prompt': '  one text prompt\nsecond line'}]

        # The subscription-login card must not carry the prompt capability.
        page.locator('.settings-tab[data-tab="oauth"]').click()
        modal.get_by_role('button', name='Antigravity', exact=True).click()
        subscription = modal.get_by_role('region', name='Antigravity')
        expect(subscription).to_be_visible()
        expect(subscription.get_by_role('textbox')).to_have_count(0)
        expect(subscription).not_to_contain_text('Send to Google')
    finally:
        context.close()
