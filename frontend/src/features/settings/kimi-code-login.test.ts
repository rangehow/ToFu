// @vitest-environment jsdom
import {afterEach, expect, it, vi} from 'vitest';
import {request} from '../../api/transport';
import type {directory} from '../../api/oauth-accounts.generated';
import {t} from '../../i18n';
import oauthPanel from '../../settings-panels/oauth.html?raw';
import {syncAntigravityAccountTab} from './antigravity-card';
import {kimiCodeLogin} from './kimi-code-login';
import {setKimiAccountDetailActive} from './oauth-accounts';
import {beginSettingsReadSession, retireSettingsReads} from './panel-read-session';
import {syncSubscriptionTab} from './subscription-navigation';
import {subscriptionPlans} from './subscription-plans';

vi.mock('../../api/transport', async importOriginal => ({
  ...await importOriginal<typeof import('../../api/transport')>(),
  request: vi.fn(),
}));

afterEach(() => {
  syncSubscriptionTab('');
  syncAntigravityAccountTab('');
  retireSettingsReads();
  subscriptionPlans.close();
  document.body.replaceChildren();
  vi.restoreAllMocks();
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

function readyKimiDirectory(revision: number): directory {
  return {revision, subscriptions: [{
    provider: 'kimi', name: 'Kimi Code', brand: 'kimi', method: 'oauth', multi_account: true,
    connected: true, account_count: 1, ready_account_count: 1,
    default_account_id: 'plan-key', model_count: 1, key_console_url: '', terms_url: '',
  }]};
}

const kimiTileStatus = () => document.getElementById('oauthDetailKimi-tile-status');

it('paints a cold Kimi tile from ready directory accounts without opening the detail', async () => {
  document.body.innerHTML = oauthPanel;
  beginSettingsReadSession();
  syncAntigravityAccountTab('oauth');
  syncSubscriptionTab('oauth');
  vi.mocked(request).mockResolvedValue(readyKimiDirectory(8));
  await subscriptionPlans.refresh();
  kimiCodeLogin.render({authenticated: false});
  await vi.waitFor(() => {
    expect(kimiTileStatus()?.textContent)
      .toBe(t('settings.subscriptionAccountCount', {n: 1}));
    expect(kimiTileStatus()?.classList.contains('authenticated')).toBe(true);
  });
  expect(document.getElementById('oauthDetailKimi')?.hidden).toBe(true);
  expect(document.getElementById('oauthKimiLogoutBtn')?.style.display).toBe('none');
  kimiCodeLogin.render({authenticated: true, provider_ready: false, model_count: 0});
  await vi.waitFor(() => expect(kimiTileStatus()?.textContent).toBe(t('settings.oauthAutomaticRecovery')));
  expect(document.getElementById('oauthKimiLogoutBtn')?.style.display).toBe('');

  kimiCodeLogin.render({authenticated: false});
  await vi.waitFor(() => expect(kimiTileStatus()?.textContent)
    .toBe(t('settings.subscriptionAccountCount', {n: 1})));
  expect(document.getElementById('oauthKimiLogoutBtn')?.style.display).toBe('none');
  expect(vi.mocked(request).mock.calls.map(([path]) => path)).toEqual(['/api/v4/oauth/subscriptions']);
});

it('submits a plan key through the shared revisioned Kimi account command', async () => {
  document.body.innerHTML = oauthPanel;
  beginSettingsReadSession();
  syncAntigravityAccountTab('oauth');
  syncSubscriptionTab('oauth');
  kimiCodeLogin.render({authenticated: false});
  const transport = vi.mocked(request);
  let enrollmentAccepted = false;
  transport.mockImplementation(async path => {
    if (path === '/api/v4/oauth/accounts?provider=kimi') {
      return enrollmentAccepted ? {revision: 8, default_account_id: 'plan-key', accounts: [{
        account_id: 'plan-key', alias: 'Work', status: 'authorized', method: 'api_key',
        credential_id: 'work-key', is_default: true, key_hint: 'key', expires_at: 0,
      }]} : {revision: 7, accounts: [], default_account_id: null};
    }
    if (path === '/api/v4/oauth/accounts/commands') {
      enrollmentAccepted = true;
      return {revision: 8};
    }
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
  await vi.waitFor(() => {
    expect(kimiTileStatus()?.textContent)
      .toBe(t('settings.subscriptionAccountCount', {n: 1}));
  });
  expect(transport.mock.calls.filter(([path]) => path === '/api/v4/oauth/accounts?provider=kimi')).toHaveLength(2);
  expect(transport.mock.calls.some(([path]) => path === '/api/v4/oauth/subscriptions')).toBe(false);
});

it('clears the last removed plan key without allowing an older directory read to restore it', async () => {
  document.body.innerHTML = oauthPanel;
  beginSettingsReadSession();
  syncAntigravityAccountTab('oauth');
  syncSubscriptionTab('oauth');
  kimiCodeLogin.render({authenticated: false});
  vi.spyOn(window, 'confirm').mockReturnValue(true);
  let removed = false;
  vi.mocked(request).mockImplementation(async path => {
    if (path === '/api/v4/oauth/subscriptions') return readyKimiDirectory(9);
    if (path === '/api/v4/oauth/accounts?provider=kimi') {
      return removed ? {revision: 10, accounts: [], default_account_id: null} : {
        revision: 9, default_account_id: 'plan-key', accounts: [{
          account_id: 'plan-key', alias: 'Work', status: 'authorized', method: 'api_key',
          credential_id: 'work-key', is_default: true, key_hint: 'key', expires_at: 0,
        }],
      };
    }
    if (path === '/api/v4/oauth/accounts/commands') {
      removed = true;
      return {revision: 10};
    }
    return {};
  });
  await subscriptionPlans.refresh();
  document.querySelector<HTMLButtonElement>('#oauthPlanTiles [data-subscription-provider=kimi]')!.click();
  const remove = await vi.waitFor(() => {
    const button = [...document.querySelectorAll<HTMLButtonElement>('#oauthKimiPlanAccounts button')]
      .find(node => node.getAttribute('aria-label') === `${t('common.remove')}: Work`);
    expect(button).toBeDefined();
    return button!;
  });
  remove.click();
  await vi.waitFor(() => expect(kimiTileStatus()?.textContent).toBe(t('settings.oauthNotLoggedIn')));
  await subscriptionPlans.refresh();
  expect(document.getElementById('oauthKimiStatus')?.textContent).toBe(t('settings.oauthNotLoggedIn'));
  expect(kimiTileStatus()?.textContent).toBe(t('settings.oauthNotLoggedIn'));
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
