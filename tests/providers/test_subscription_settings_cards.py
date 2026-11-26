"""Settings → Subscription sign-in: Kimi Code and plan-key account cards.

The cards run in the real `static/settings_panels/oauth.html` markup with the
typed owners (`kimi-code-login.ts`, `subscription-plans.ts`), the shared OAuth
panel lifetime and the generated subscription-account client. Transport is
synthetic: no sign-in or provider request leaves the process.
"""
import json
import subprocess
from pathlib import Path

import pytest

from tests._runtime_sections import _require_frontend_bundler

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]
SETTINGS = ROOT / 'frontend/src/features/settings'


@pytest.fixture(scope='module')
def cards_bundle(tmp_path_factory):
    directory = tmp_path_factory.mktemp('subscription-settings-cards')
    entry = directory / 'entry.ts'
    entry.write_text('\n'.join([
        'export {featureRegistry as bridge} from ' + json.dumps(str(ROOT/'frontend/src/feature-registry')) + ';',
        'export {kimiCodeLogin} from ' + json.dumps(str(SETTINGS/'kimi-code-login')) + ';',
        'export {subscriptionPlans, preparePlanDetail} from ' + json.dumps(str(SETTINGS/'subscription-plans')) + ';',
        'export {captureOAuthPanel} from ' + json.dumps(str(SETTINGS/'oauth-panel-lifetime')) + ';',
        'export {beginSettingsReadSession} from ' + json.dumps(str(SETTINGS/'panel-read-session')) + ';',
        'import ' + json.dumps(str(SETTINGS/'core-panel')) + ';',
        'import ' + json.dumps(str(SETTINGS/'save-export')) + ';',
    ]))
    _require_frontend_bundler()
    output = directory / 'cards.cjs'
    result = subprocess.run(['node', 'scripts/vite_test_bundle.mjs', str(entry),
        '--bundle', '--platform=node', '--format=cjs', f'--outfile={output}'],
        cwd=ROOT, capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stderr
    return output


HARNESS = r'''
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {JSDOM} = require(path.join(ROOT, 'node_modules/jsdom'));
const panel = fs.readFileSync(path.join(ROOT, 'static/settings_panels/oauth.html'), 'utf8');
const dom = new JSDOM(`<!doctype html><body><div id="settingsModal" class="open">${panel}</div></body>`,
  {url: 'http://localhost'});
for (const name of ['window', 'document', 'localStorage', 'HTMLElement', 'HTMLInputElement',
    'HTMLButtonElement', 'HTMLAnchorElement', 'HTMLSelectElement', 'HTMLTextAreaElement',
    'MutationObserver', 'AbortController', 'AbortSignal', 'Event', 'CustomEvent']) {
  global[name] = name === 'window' ? dom.window : dom.window[name];
}
dom.window.confirm = () => confirmAnswer;
Object.defineProperty(global, 'confirm', {value: dom.window.confirm, configurable: true});
const copied = [];
Object.defineProperty(dom.window.navigator, 'clipboard',
  {value: {writeText: async text => { copied.push(text); }}, configurable: true});
Object.defineProperty(global, 'navigator', {value: dom.window.navigator, configurable: true});
const timers = new Map(); let timerId = 0;
dom.window.setTimeout = callback => { timers.set(++timerId, {callback, repeat: false}); return timerId; };
dom.window.clearTimeout = id => { timers.delete(id); };
dom.window.setInterval = callback => { timers.set(++timerId, {callback, repeat: true}); return timerId; };
dom.window.clearInterval = id => { timers.delete(id); };
const intervals = () => [...timers.values()].filter(timer => timer.repeat).length;
const {bridge, kimiCodeLogin, subscriptionPlans, preparePlanDetail,
       captureOAuthPanel, beginSettingsReadSession} = require(BUILT);
const tick = () => new Promise(resolve => setImmediate(resolve));
const settle = async () => { for (let i = 0; i < 16; i++) await tick(); };
const advance = async () => {
  for (const [id, timer] of [...timers]) { if (!timer.repeat) timers.delete(id); timer.callback(); }
  await settle();
};
const clone = value => JSON.parse(JSON.stringify(value));
const defer = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return {promise, resolve}; };
const byId = id => document.getElementById(id);
const VERIFY = 'https://auth.fixture.invalid/device?user_code=WXYZ-1234';

// ── Kimi Code ──────────────────────────────────────────────────────────
let kimi = {status: 'not_started', authenticated: false};
let statusReads = 0, catalogRefreshes = 0, confirmAnswer = true, confirmations = 0;
const loads = [], alerts = [], deviceLogins = [], logouts = [], out = {};
const statusPorts = {
  read: async () => { statusReads++; return {claude: {}, codex: {}, kimi: clone(kimi)}; },
  publish: data => kimiCodeLogin.render(data.kimi),
};
const ports = {
  loadStatus(fromRepoll) {
    loads.push(!!fromRepoll);
    const view = captureOAuthPanel();
    return view ? view.loadStatus(statusPorts, !!fromRepoll) : null;
  },
  refreshCatalog() { catalogRefreshes++; return Promise.resolve({}); },
};
let deviceResponse = () => ({ok: true, status: 200,
  json: async () => ({status: 'started', user_code: 'WXYZ-1234', verification_url: VERIFY})});

// ── Plan-key directory and account client ─────────────────────────────
const PLAN_DIRECTORY = {
  revision: 3,
  subscriptions: [
    {provider: 'bailian_coding_plan', name: 'Bailian Coding Plan', brand: 'qwen',
     method: 'plan_key', multi_account: true, connected: false, account_count: 0,
     ready_account_count: 0, default_account_id: null, model_count: 0,
     key_console_url: 'https://console.fixture.invalid/bailian',
     terms_url: 'https://docs.fixture.invalid/bailian'},
    {provider: 'minimax_mplan', name: 'MiniMax M Plan', brand: 'minimax',
     method: 'plan_key', multi_account: true, connected: true, account_count: 1,
     ready_account_count: 1, default_account_id: 'oa_' + 'b'.repeat(32),
     model_count: 2, key_console_url: 'javascript:alert(1)', terms_url: ''},
    {provider: 'claude', name: 'Claude (Pro/Max)', brand: 'claude', method: 'oauth',
     multi_account: false, connected: true, account_count: 1, ready_account_count: 1,
     default_account_id: null, model_count: 4, key_console_url: '', terms_url: ''},
  ],
};
const accountState = {
  bailian_coding_plan: {revision: 5, default_account_id: null, accounts: []},
  minimax_mplan: {revision: 9, default_account_id: 'oa_' + 'b'.repeat(32),
    accounts: [{account_id: 'oa_' + 'b'.repeat(32), alias: 'Main', status: 'authorized',
      method: 'api_key', credential_id: 'cred_m', is_default: true,
      key_hint: '****m', expires_at: 0}]},
};
const accountCommands = [];
global.fetch = async (input, init = {}) => {
  const url = new URL(typeof input === 'string' ? input : input.url, 'http://localhost');
  const reply = (data, status = 200) => new Response(
    JSON.stringify({data, meta: {}}),
    {status, headers: {'content-type': 'application/json'}});
  if (url.pathname === '/api/v4/oauth/accounts') {
    const provider = url.searchParams.get('provider');
    return reply({provider, ...accountState[provider]});
  }
  if (url.pathname === '/api/v4/oauth/usage') {
    return reply({source: 'local_record', plans: {}});
  }
  if (url.pathname === '/api/v4/oauth/usage/quotas') {
    return reply({status: 'ok', readAt: 1, planQuotas: {}});
  }
  if (url.pathname === '/api/v4/oauth/accounts/commands') {
    const body = JSON.parse(init.body);
    accountCommands.push(body);
    const state = accountState[body.provider];
    if (body.action === 'add') {
      const account_id = 'oa_' + 'a'.repeat(32);
      state.accounts.push({account_id, alias: body.alias || '', status: 'authorized',
        method: 'api_key', credential_id: 'cred_a', is_default: true,
        key_hint: '****a', expires_at: 0});
      state.default_account_id = account_id;
      state.revision++;
      return reply({account_id, revision: state.revision});
    }
    if (body.action === 'remove') {
      state.accounts = state.accounts.filter(row => row.account_id !== body.account_id);
      state.default_account_id = null;
      state.revision++;
      return reply({revision: state.revision});
    }
    state.revision++;
    return reply({revision: state.revision});
  }
  return reply({}, 404);
};

bridge._stgModelRouting = null;
bridge.showConfirm = async () => { confirmations++; return confirmAnswer; };
bridge.showAlert = message => { alerts.push(String(message)); };
bridge.Api = {
  oauth: {
    deviceLoginPost: async provider => { deviceLogins.push(provider); return deviceResponse(); },
    logoutPost: async provider => {
      logouts.push(provider); kimi = {status: 'not_started', authenticated: false};
      return {ok: true, status: 200, json: async () => ({ok: true})};
    },
  },
  providers: {templates: async () => ({items: []})},
};
const planPorts = {directory: async () => clone(PLAN_DIRECTORY)};
const card = key => document.querySelector(`#oauthPlanKeyCards [data-plan-key="${key}"]`);
async function main() {
SCENARIO
}
main().then(() => console.log(JSON.stringify(out))).catch(error => {
  console.error(error); process.exitCode = 1;
}).finally(() => { subscriptionPlans.close(); dom.window.close(); });
'''


def run_cards(bundle, scenario):
    script = HARNESS.replace('ROOT', json.dumps(str(ROOT))).replace('BUILT', json.dumps(str(bundle)))
    result = subprocess.run(['node', '-e', script.replace('SCENARIO', scenario)],
                            cwd=ROOT, capture_output=True, text=True, timeout=60)
    assert result.returncode == 0, result.stdout + result.stderr
    return json.loads(result.stdout.strip().splitlines()[-1])


CASES = {
'kimi_signed_out': r'''
  beginSettingsReadSession(); await ports.loadStatus(false);
  assert.equal(byId('oauthKimiStatus').textContent, 'settings.oauthNotLoggedIn');
  assert.equal(byId('oauthKimiLoginBtn').style.display, '');
  assert.equal(byId('oauthKimiLogoutBtn').style.display, 'none');
  assert.equal(byId('oauthKimiDevice').style.display, 'none');
  assert.ok(byId('oauthKimiIcon').childElementCount > 0);
  out.complete = true;
''',
'kimi_device_login_connects': r'''
  beginSettingsReadSession(); await ports.loadStatus(false);
  await kimiCodeLogin.start(ports);
  assert.deepEqual(deviceLogins, ['kimi']);
  assert.equal(byId('oauthKimiDevice').style.display, '');
  assert.equal(byId('oauthKimiDeviceCode').textContent, 'WXYZ-1234');
  assert.equal(byId('oauthKimiDeviceLink').href, VERIFY);
  assert.equal(byId('oauthKimiStatus').textContent, 'settings.oauthWaitingAuth');
  assert.equal(intervals(), 1);
  kimi = {status: 'waiting_callback', authenticated: false,
          device: {user_code: 'WXYZ-1234', verification_url: VERIFY}};
  await advance();
  assert.equal(intervals(), 1); assert.equal(catalogRefreshes, 0);
  assert.equal(byId('oauthKimiDevice').style.display, '');
  kimi = {status: 'completed', authenticated: true, provider_ready: true, model_count: 5, expire: 1893456000};
  await advance();
  assert.equal(intervals(), 0); assert.equal(catalogRefreshes, 1);
  assert.equal(loads[loads.length - 1], false);
  assert.equal(byId('oauthKimiDevice').style.display, 'none');
  assert.equal(byId('oauthKimiLoginBtn').style.display, 'none');
  assert.equal(byId('oauthKimiLogoutBtn').style.display, '');
  assert.match(byId('oauthKimiStatus').className, /authenticated/);
  assert.equal(byId('oauthKimiExpiry').textContent, 'settings.oauthKimiExpires');
  out.complete = true;
''',
'kimi_unsafe_verification_link': r'''
  deviceResponse = () => ({ok: true, status: 200,
    json: async () => ({status: 'started', user_code: 'CODE-0001', verification_url: 'javascript:alert(1)'})});
  beginSettingsReadSession(); const before = byId('oauthKimiDeviceLink').href;
  await kimiCodeLogin.start(ports);
  assert.equal(byId('oauthKimiDeviceCode').textContent, 'CODE-0001');
  assert.equal(byId('oauthKimiDeviceLink').href, before);
  assert.ok(before.startsWith('https://'));
  out.complete = true;
''',
'kimi_login_refused': r'''
  deviceResponse = () => ({ok: false, status: 502,
    json: async () => ({error: {message: 'synthetic refusal'}})});
  beginSettingsReadSession(); await kimiCodeLogin.start(ports);
  assert.deepEqual(alerts, ['settings.oauthLoginFailed']);
  assert.equal(byId('oauthKimiLoginBtn').disabled, false);
  assert.equal(byId('oauthKimiLoginBtn').textContent, 'settings.oauthDeviceLogin');
  assert.equal(byId('oauthKimiDevice').style.display, 'none');
  assert.equal(intervals(), 0);
  out.complete = true;
''',
'kimi_close_during_login': r'''
  beginSettingsReadSession(); const gate = defer(), respond = deviceResponse;
  bridge.Api.oauth.deviceLoginPost = async provider => {
    deviceLogins.push(provider); await gate.promise; return respond();
  };
  const pending = kimiCodeLogin.start(ports); await tick();
  bridge.closeSettings(); gate.resolve(); await pending;
  assert.deepEqual(deviceLogins, ['kimi']);
  assert.equal(byId('oauthKimiDevice').style.display, 'none');
  assert.equal(intervals(), 0); assert.deepEqual(alerts, []);
  out.complete = true;
''',
'kimi_expired_login': r'''
  kimi = {status: 'not_started', authenticated: false, auth_issue: 'refresh_invalidated'};
  beginSettingsReadSession(); await ports.loadStatus(false);
  assert.equal(byId('oauthKimiStatus').textContent, 'settings.oauthKimiSignInAgain');
  assert.match(byId('oauthKimiStatus').className, /error/);
  assert.equal(byId('oauthKimiLoginBtn').style.display, '');
  assert.equal(byId('oauthKimiLogoutBtn').style.display, 'none');
  out.complete = true;
''',
'kimi_logout': r'''
  kimi = {status: 'completed', authenticated: true, provider_ready: true, model_count: 5};
  beginSettingsReadSession(); await ports.loadStatus(false);
  assert.equal(byId('oauthKimiExpiry').textContent, 'settings.oauthConnectedAccount');
  confirmAnswer = false; await kimiCodeLogin.logout(ports);
  assert.deepEqual(logouts, []); assert.equal(byId('oauthKimiLogoutBtn').style.display, '');
  confirmAnswer = true; await kimiCodeLogin.logout(ports);
  assert.deepEqual(logouts, ['kimi']); assert.equal(confirmations, 2); assert.equal(catalogRefreshes, 1);
  assert.equal(byId('oauthKimiStatus').textContent, 'settings.oauthNotLoggedIn');
  assert.equal(byId('oauthKimiLoginBtn').style.display, '');
  assert.equal(byId('oauthKimiLogoutBtn').style.display, 'none');
  out.complete = true;
''',
'kimi_copy_code': r'''
  beginSettingsReadSession(); await kimiCodeLogin.start(ports);
  const button = byId('oauthKimiDevice').querySelector('button');
  await kimiCodeLogin.copyCode(button);
  assert.deepEqual(copied, ['WXYZ-1234']);
  assert.equal(button.textContent, 'settings.oauthCopied');
  await advance();
  assert.equal(button.textContent, 'settings.oauthCopyCode');
  out.complete = true;
''',
'plans_render_directory': r'''
  beginSettingsReadSession(); await subscriptionPlans.refresh(planPorts);
  const keys = [...document.querySelectorAll('#oauthPlanKeyCards [data-plan-key]')]
    .map(row => row.dataset.planKey);
  assert.deepEqual(keys, ['bailian_coding_plan', 'minimax_mplan']);
  const plan = card('bailian_coding_plan');
  assert.equal(plan.querySelector('.oauth-account-method').textContent,
    'settings.subscriptionAccountMethodKey');
  assert.equal(plan.querySelector('.oauth-status-badge').textContent,
    'settings.oauthNotLoggedIn');
  assert.equal(plan.querySelector('input'), null);
  const links = [...plan.querySelectorAll('a')];
  assert.deepEqual(links.map(anchor => anchor.href),
    ['https://console.fixture.invalid/bailian', 'https://docs.fixture.invalid/bailian']);
  assert.ok(links.every(anchor => anchor.target === '_blank' && anchor.rel === 'noopener noreferrer'));
  assert.equal(card('minimax_mplan').querySelectorAll('a').length, 0);
  assert.match(card('minimax_mplan').querySelector('.oauth-status-badge').className, /authenticated/);
  out.complete = true;
''',
'plans_add_account_opens_key_form': r'''
  beginSettingsReadSession(); await subscriptionPlans.refresh(planPorts);
  const plan = card('bailian_coding_plan');
  preparePlanDetail(plan); await settle();
  const add = [...plan.querySelectorAll('button')]
    .find(button => button.textContent === 'settings.subscriptionAccountsAdd');
  assert.ok(add, 'Add account button');
  add.click(); await settle();
  const form = plan.querySelector('.oauth-account-key-form');
  assert.ok(form, 'inline key form');
  const inputs = form.querySelectorAll('input');
  assert.equal(inputs[0].type, 'password');
  inputs[0].value = 'sk-sp-synthetic-plan-key';
  inputs[1].value = 'Work';
  form.querySelector('button[type="submit"]').click(); await settle();
  assert.deepEqual(accountCommands.map(row => [row.action, row.method, row.api_key, row.alias]), [
    ['add', 'api_key', 'sk-sp-synthetic-plan-key', 'Work']]);
  const rows = plan.querySelectorAll('.oauth-account-row');
  assert.equal(rows.length, 1);
  assert.match(rows[0].textContent, /settings.oauthAccountAuthorized|Authorized/);
  assert.match(rows[0].textContent, /Work/);
  const details = plan.querySelector('details.oauth-account-details');
  assert.ok(details, 'account detail disclosure');
  assert.equal(details.open, true);
  assert.equal(details.querySelector('summary').textContent,
    'settings.subscriptionAccountDetailsNoQuota');
  out.complete = true;
''',
'plans_remove_last_account_disconnects': r'''
  beginSettingsReadSession(); await subscriptionPlans.refresh(planPorts);
  const plan = card('minimax_mplan');
  preparePlanDetail(plan); await settle();
  assert.equal(plan.querySelectorAll('.oauth-account-row').length, 1);
  const remove = [...plan.querySelectorAll('button')]
    .find(button => button.textContent === 'common.remove');
  assert.ok(remove);
  confirmAnswer = true; remove.click(); await settle();
  assert.deepEqual(accountCommands.map(row => row.action), ['remove']);
  assert.equal(plan.querySelectorAll('.oauth-account-row').length, 0);
  assert.equal(plan.querySelector('details.oauth-account-details').hidden, true);
  assert.equal(plan.querySelector('.oauth-status-badge').textContent,
    'settings.oauthNotLoggedIn');
  out.complete = true;
''',
'plans_close_retires_late_directory': r'''
  beginSettingsReadSession(); const gate = defer();
  const pending = subscriptionPlans.refresh({directory: () => gate.promise}); await tick();
  bridge.closeSettings(); gate.resolve(clone(PLAN_DIRECTORY)); await pending;
  assert.equal(byId('oauthPlanKeyCards').childElementCount, 0);
  out.complete = true;
''',
}


@pytest.mark.parametrize('scenario', sorted(CASES))
def test_subscription_settings_cards(cards_bundle, scenario):
    assert run_cards(cards_bundle, CASES[scenario]) == {'complete': True}