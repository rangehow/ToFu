"""Plan-key subscriptions hold several independent accounts in one card."""
from urllib.parse import urlparse

import pytest

pytestmark = pytest.mark.visual


def test_plan_subscription_multiple_accounts(browser, live_server, tmp_path):
    from playwright.sync_api import expect

    context = browser.new_context(viewport={'width': 1280, 'height': 980},
                                  service_workers='block')
    context.add_init_script("localStorage.setItem('tofu_ui_lang','en');"
                            "localStorage.setItem('tofu_onboarding_v1_done','1');")
    origin = urlparse(live_server).netloc
    state = {'revision': 4, 'accounts': [], 'commands': [], 'next': 0}

    def success(route, data):
        return route.fulfill(json={'data': data, 'meta': {}})

    def account_row(index):
        return {
            'account_id': 'oa_' + f'{index:032x}',
            'alias': '', 'status': 'authorized', 'method': 'api_key',
            'credential_id': f'cred-{index}', 'is_default': index == 1,
            'key_hint': '****' + str(index), 'expires_at': 0,
        }

    def inventory():
        return {'provider': 'opencode_go', 'revision': state['revision'],
                'default_account_id': next(
                    (row['account_id'] for row in state['accounts'] if row['is_default']), None),
                'accounts': [dict(row) for row in state['accounts']]}

    def quotas():
        quotas = {}
        for index, row in enumerate(state['accounts'], start=1):
            if index == 1:
                # The first account's plan publishes quota only to an
                # account-level credential; the card must name that, not 0%.
                quotas[row['account_id']] = {
                    'source': 'provider_api', 'status': 'unavailable',
                    'reason': 'account_credential_required'}
                continue
            quotas[row['account_id']] = {
                'source': 'provider_api', 'status': 'ok', 'captured_at': 1_764_000_000,
                'windows': [
                    {'name': 'rolling', 'used_percent': 10 * index,
                     'remaining_percent': 100 - 10 * index,
                     'resets_at': 1_764_003_600},
                    {'name': 'weekly', 'used_percent': 20 * index,
                     'remaining_percent': 100 - 20 * index,
                     'resets_at': 1_764_600_000},
                    {'name': 'monthly', 'used_percent': 5 * index,
                     'remaining_percent': 100 - 5 * index,
                     'resets_at': 1_767_000_000},
                ],
            }
        return {'status': 'ok', 'readAt': 1_764_000_000, 'planQuotas': {
            'opencode_go': {'source': 'provider_api', 'status': 'ok',
                            'accounts': quotas}}}

    def usage():
        return {'source': 'local_record', 'plans': {}}

    def intercept(route):
        parsed = urlparse(route.request.url)
        if parsed.netloc != origin:
            return route.abort()
        if parsed.path == '/api/v4/oauth/subscriptions':
            return success(route, {'revision': 1, 'subscriptions': [{
                'provider': 'opencode_go', 'name': 'OpenCode Go', 'brand': 'opencode',
                'method': 'plan_key', 'multi_account': True,
                'connected': bool(state['accounts']),
                'account_count': len(state['accounts']),
                'ready_account_count': len(state['accounts']),
                'default_account_id': inventory()['default_account_id'],
                'model_count': 27,
                'key_console_url': 'https://opencode.ai/console/go',
                'terms_url': 'https://opencode.ai/docs/console/go/',
            }]})
        if parsed.path == '/api/v4/oauth/accounts':
            return success(route, inventory())
        if parsed.path == '/api/v4/oauth/usage/quotas':
            return success(route, quotas())
        if parsed.path == '/api/v4/oauth/usage':
            return success(route, usage())
        if parsed.path == '/api/v4/oauth/accounts/commands':
            body = route.request.post_data_json
            state['commands'].append(body)
            assert body['expected_revision'] == state['revision']
            if body['action'] == 'add':
                state['next'] += 1
                row = account_row(state['next'])
                row['alias'] = body.get('alias') or ''
                if not any(item['is_default'] for item in state['accounts']):
                    row['is_default'] = True
                state['accounts'].append(row)
                state['revision'] += 1
                return success(route, {'account_id': row['account_id'],
                                       'revision': state['revision']})
            account_id = body['account_id']
            if body['action'] == 'default':
                for row in state['accounts']:
                    row['is_default'] = row['account_id'] == account_id
            elif body['action'] == 'remove':
                state['accounts'] = [row for row in state['accounts']
                                     if row['account_id'] != account_id]
            elif body['action'] == 'rename':
                for row in state['accounts']:
                    if row['account_id'] == account_id:
                        row['alias'] = body['alias']
            state['revision'] += 1
            return success(route, {'revision': state['revision']})
        if parsed.path == '/api/v4/oauth/status':
            return success(route, {'claude': {'status': 'not_started'},
                                   'codex': {'status': 'not_started'},
                                   'kimi': {'status': 'not_started'}})
        if parsed.path == '/api/v4/update/check':
            return route.abort()
        if parsed.path.startswith('/api/oauth') or '/oauth/' in parsed.path:
            return route.abort()
        return route.continue_()

    context.route('**/*', intercept)
    try:
        page = context.new_page()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.TofuModules && window.TofuModules.version === 3')
        page.locator('[data-tofu-action="openSettings()"]').first.click()
        page.locator('.settings-tab[data-tab="oauth"]').click()
        tile = page.locator(
            '#oauthSubscriptionOverview [aria-controls="oauthPlanDetail-opencode_go"]')
        expect(tile).to_contain_text('Not logged in')
        tile.click()
        panel = page.locator('#oauthPlanDetail-opencode_go')
        expect(panel.get_by_role('button', name='Add account')).to_be_visible()

        def add(key, alias):
            panel.get_by_role('button', name='Add account').click()
            form = panel.locator('.oauth-account-key-form')
            inputs = form.locator('input')
            inputs.nth(0).fill(key)
            inputs.nth(1).fill(alias)
            form.get_by_role('button', name='Connect account').click()

        add('sk-plan-a', 'Work')
        expect(panel.get_by_role('listitem')).to_have_count(1)
        expect(panel.get_by_role('listitem')).to_contain_text('Work')
        add('sk-plan-b', 'Personal')
        expect(panel.get_by_role('listitem')).to_have_count(2)
        rows = panel.get_by_role('listitem')
        personal = rows.filter(has_text='Personal')
        work = rows.filter(has_text='Work')
        expect(personal.locator('.oauth-account-quota .oauth-quota-row')).to_have_count(3)
        expect(work.locator('.oauth-account-quota')).to_be_visible()
        expect(work).to_contain_text('Aliyun AccessKey')
        expect(work).not_to_contain_text('%')
        expect(personal).to_contain_text('Plan quota')
        page.locator('#settingsModal .settings-panel').screenshot(
            path=tmp_path / 'plan-accounts-filled.png')

        personal.get_by_role('button', name='Set as default: Personal').click()
        expect(personal).to_contain_text('Default account')
        expect(work).not_to_contain_text('Default account')

        page.on('dialog', lambda dialog: dialog.accept())
        work.get_by_role('button', name='Remove: Work').click()
        expect(rows).to_have_count(1)
        personal.get_by_role('button', name='Remove: Personal').click()
        expect(rows).to_have_count(0)
        expect(panel.locator('.oauth-status-badge')).to_have_text('Not logged in')
        assert [command['action'] for command in state['commands']] == [
            'add', 'add', 'default', 'remove', 'remove']
        page.locator('#settingsModal .settings-panel').screenshot(
            path=tmp_path / 'plan-accounts.png')
    finally:
        context.close()