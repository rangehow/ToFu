// @vitest-environment jsdom
import {afterEach, expect, it, vi} from 'vitest';
import {request} from '../../api/transport';
import {t} from '../../i18n';
import oauthPanel from '../../settings-panels/oauth.html?raw';
import {syncAntigravityAccountTab} from './antigravity-card';
import {kimiCodeLogin} from './kimi-code-login';
import {setKimiAccountDetailActive} from './oauth-accounts';
import {beginSettingsReadSession, retireSettingsReads} from './panel-read-session';
import {syncSubscriptionTab} from './subscription-navigation';

vi.mock('../../api/transport', async importOriginal => ({
  ...await importOriginal<typeof import('../../api/transport')>(),
  request: vi.fn(),
}));

afterEach(() => {
  syncSubscriptionTab('');
  syncAntigravityAccountTab('');
  retireSettingsReads();
  document.body.replaceChildren();
  vi.resetAllMocks();
});

it('opens Kimi through the existing plan-key account panel', () => {
  document.body.innerHTML = oauthPanel;
  const detail = document.getElementById('oauthDetailKimi');
  expect(detail?.dataset.subscriptionMethod).toBe('plan_key');
  expect(detail?.querySelector('#oauthKimiPlanAccounts')).toBeInstanceOf(HTMLElement);
  expect(detail?.querySelector('a[data-i18n="settings.subscriptionPlanGetKey"]')?.getAttribute('href'))
    .toBe('https://www.kimi.com/code/console');
  expect(detail?.querySelector('#oauthKimiLoginBtn')).toBeNull();
});

it('lists Kimi with plan-key subscriptions and keeps its account panel reachable', () => {
  document.body.innerHTML = oauthPanel;
  beginSettingsReadSession();
  syncAntigravityAccountTab('oauth');
  syncSubscriptionTab('oauth');
  const tile = document.querySelector<HTMLButtonElement>('#oauthPlanTiles [data-subscription-provider=kimi]');
  expect(tile).toBeInstanceOf(HTMLButtonElement);
  expect(document.querySelector('#oauthSignInTiles [data-subscription-provider=kimi]')).toBeNull();
  tile!.click();
  expect(document.getElementById('oauthDetailKimi')?.hidden).toBe(false);
  expect(document.querySelector('#oauthKimiPlanAccounts [role=status]')).toBeInstanceOf(HTMLElement);
});

it('submits a plan key through the shared revisioned Kimi account command', async () => {
  document.body.innerHTML = oauthPanel;
  beginSettingsReadSession();
  const transport = vi.mocked(request);
  transport.mockImplementation(async path => {
    if (path === '/api/v4/oauth/accounts?provider=kimi') {
      return {revision: 7, accounts: [], default_account_id: null};
    }
    if (path === '/api/v4/oauth/accounts/commands') return {revision: 8};
    return {};
  });
  setKimiAccountDetailActive(true);
  const plan = document.getElementById('oauthKimiPlanAccounts')!;
  const addButton = await vi.waitFor(() => {
    const button = [...plan.querySelectorAll('button')].find(
      node => node.getAttribute('aria-label') === t('settings.subscriptionAccountsAdd'),
    );
    expect(button).toBeDefined();
    return button!;
  });
  addButton.click();
  const form = plan.querySelector<HTMLFormElement>('.oauth-account-key-form')!;
  const key = form.querySelector<HTMLInputElement>('input[type=password]')!;
  key.value = 'synthetic-kimi-plan-key';
  form.dispatchEvent(new Event('submit', {bubbles: true, cancelable: true}));
  await vi.waitFor(() => expect(transport).toHaveBeenCalledWith('/api/v4/oauth/accounts/commands', {
    method: 'POST',
    json: {action: 'add', provider: 'kimi', method: 'api_key', api_key: key.value, expected_revision: 7},
  }));
});

it('keeps the sign-out action available for a retained OAuth login', () => {
  document.body.innerHTML = oauthPanel;
  const logout = document.getElementById('oauthKimiLogoutBtn');
  kimiCodeLogin.render({authenticated: true, model_count: 2});
  expect(logout?.style.display).toBe('');
  expect(document.getElementById('oauthKimiStatus')?.classList.contains('authenticated')).toBe(true);

  kimiCodeLogin.render({authenticated: false});
  expect(logout?.style.display).toBe('none');
});

it('shows the plan-key default alongside the retained OAuth default', async () => {
  document.body.innerHTML = oauthPanel;
  beginSettingsReadSession();
  vi.mocked(request).mockImplementation(async path => {
    if (path !== '/api/v4/oauth/accounts?provider=kimi') return {};
    return {revision: 3, default_account_id: 'retained', accounts: [
      {account_id: 'retained', alias: 'Retained OAuth', status: 'authorized',
        method: 'oauth', credential_id: '', is_default: true, key_hint: '', expires_at: 0},
      {account_id: 'active-key', alias: 'Work', status: 'authorized',
        method: 'api_key', credential_id: 'work-key', is_default: true, key_hint: 'key', expires_at: 0},
    ]};
  });
  setKimiAccountDetailActive(true);
  await vi.waitFor(() => {
    expect(document.querySelector('[data-account-id=retained] .oauth-account-default')).toBeInstanceOf(HTMLElement);
    expect(document.querySelector('[data-account-id=active-key] .oauth-account-default')).toBeInstanceOf(HTMLElement);
  });
});
