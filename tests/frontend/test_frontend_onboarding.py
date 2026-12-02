"""tests/frontend/test_frontend_onboarding.py — the first-run wizard.

WHY
---
A fresh Tofu install boots into a working chat UI with zero models
configured. The wizard asks the ONE question a new user can answer ("API key
or subscription?") and drives the existing surfaces from there. Its owner
lives in `frontend/src/surfaces/onboarding/` as a lazy declarative lit-html
surface so returning users pay zero first-screen bundle bytes.

WHAT IS PINNED
--------------
Behavioural (bundles and drives the REAL `frontend/src/surfaces/onboarding/index.ts`
in jsdom):
  1. first call renders the chooser as `.modal-overlay open` — the exact
     selector tests/conftest.py::_dismiss_onboarding_modals strips on
     keyless test servers (the 12-failure e2e class lives behind this pin);
  2. the dismissal flag suppresses re-nags, and `force` (?setup=1) bypasses it;
  3. API path: validation → probe → owner-scoped ProviderAccess CAS create →
     done step + dropdown refresh;
  4. API path failure surfaces the error and persists NOTHING;
  5. OAuth path: one click closes the wizard, marks it done, and hands off
     to Settings → 订阅登录 with the login auto-kicked;
  6. skip closes + marks done.

Static ratchets:
  R1 main_toolbar_ui.js delegates to runtimeScope.maybeShowOnboarding with
     `force: fromBootstrap` and keeps the legacy openSettings fallback
     (stale-bundle path);
  R2 every onboard.* key used by the onboarding surface exists in both locales;
  R3 onboarding.js is retired from eager app-runtime.js, lazy-loaded via
     `frontend/src/application.ts`, and absent from the raw page shell.

NEUTER: cutting the ProviderAccess create turns pin 3 red; cutting the
oauth handoff delegation turns pin 5 red.
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import tempfile
import textwrap
from pathlib import Path

import pytest

from tests._jsdom import require_node_modules
from tests._runtime_sections import runtime_section_names, runtime_section_path

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parent.parent.parent
ONBOARD_DIR = ROOT / 'frontend/src/surfaces/onboarding'
ONBOARD_INDEX = ONBOARD_DIR / 'index.ts'
ONBOARD_VIEW = ONBOARD_DIR / 'view.ts'
APPLICATION_TS = ROOT / 'frontend/src/application.ts'
TOOLBAR_JS = Path(runtime_section_path('main/main_toolbar_ui.js'))
LOCALE_DIR = ROOT / 'frontend/src/i18n/locales'
INDEX_HTML = ROOT / 'index.html'


def _node() -> str:
    exe = shutil.which('node')
    require_node_modules('jsdom')
    require_node_modules('esbuild')
    return exe


def _bundle_surface(neuter=None) -> str:
    esbuild = ROOT / 'node_modules' / '.bin' / 'esbuild'
    if neuter is None:
        proc = subprocess.run(
            [str(esbuild), str(ONBOARD_INDEX), '--bundle', '--format=cjs'],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        assert proc.returncode == 0, f'esbuild failed: {proc.stderr[:1500]}'
        return proc.stdout

    body = ONBOARD_INDEX.read_text(encoding='utf-8')
    rewritten = neuter(body)
    assert rewritten != body, (
        'NEUTER substitution did not apply — the anchor text is gone, so '
        'this run proves nothing about whether the guard bites'
    )
    with tempfile.NamedTemporaryFile(
        dir=ONBOARD_DIR,
        prefix='_neuter_',
        suffix='.ts',
        mode='w',
        encoding='utf-8',
        delete=True,
    ) as tmp:
        tmp.write(rewritten)
        tmp.flush()
        proc = subprocess.run(
            [str(esbuild), tmp.name, '--bundle', '--format=cjs'],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
    assert proc.returncode == 0, f'esbuild failed: {proc.stderr[:1500]}'
    return proc.stdout


HARNESS = textwrap.dedent("""
    const {{ JSDOM }} = require('jsdom');
    const dom = new JSDOM(`<!DOCTYPE html><body></body>`,
                          {{ url: 'http://localhost/' }});
    global.window = dom.window;
    global.document = dom.window.document;
    global.localStorage = dom.window.localStorage;
    global.Node = dom.window.Node;
    global.Element = dom.window.Element;
    global.HTMLElement = dom.window.HTMLElement;
    global.Comment = dom.window.Comment;
    global.DocumentFragment = dom.window.DocumentFragment;
    global.Event = dom.window.Event;
    global.KeyboardEvent = dom.window.KeyboardEvent;
    global.MouseEvent = dom.window.MouseEvent;
    global.CustomEvent = dom.window.CustomEvent;
    global.AbortController = dom.window.AbortController;
    global.AbortSignal = dom.window.AbortSignal;

    const mod = {{ exports: {{}} }};
    const fn = new Function('exports', 'require', 'module', {bundle_json});
    fn(mod.exports, require, mod);
    const {{ createOnboardingController }} = mod.exports;

    const rec = {{
      probeArgs: null, createPayload: null, routingGets: 0,
      openSettings: 0, switchTab: null, oauthLogin: null, repopulate: 0,
    }};
    let probeResult = null;
    const ctrl = createOnboardingController({{
      t: (k, vars) => (vars ? k + '|' + JSON.stringify(vars) : k),
      probeProvider: (url, key) => {{
        rec.probeArgs = {{ url, key, mp: '' }};
        return Promise.resolve(probeResult);
      }},
      getModelRouting: () => {{
        rec.routingGets++;
        return Promise.resolve({{ revision: 7 }});
      }},
      createProvider: (bundle, revision) => {{
        rec.createPayload = {{ bundle, revision }};
        return Promise.resolve({{ ok: true, revision: 8 }});
      }},
      repopulateModels: () => {{ rec.repopulate++; }},
      openSettings: () => {{ rec.openSettings++; }},
      switchSettingsTab: (tab) => {{ rec.switchTab = tab; }},
      startOAuthLogin: (p) => {{ rec.oauthLogin = p; }},
    }});

    (async () => {{
      const out = {{}};

      // (1) first call → chooser, overlay carries the e2e dismiss contract.
      out.tookOver = ctrl.maybeShow({{}});
      const m0 = document.getElementById('onboardingModal');
      out.overlayContract = !!(m0 && m0.classList.contains('modal-overlay')
                               && m0.classList.contains('open'));
      out.chooserCards = !!document.getElementById('obCardApi')
                      && !!document.getElementById('obCardOauth');
      // second call while open → no duplicate modal
      ctrl.maybeShow({{}});
      out.noDuplicate = document.querySelectorAll('#onboardingModal').length === 1;

      // (2) dismissal flag suppresses; force bypasses.
      document.getElementById('obSkip').click();
      out.skipClosed = !document.getElementById('onboardingModal');
      out.skipMarked = localStorage.getItem('tofu_onboarding_v1_done') === '1';
      out.suppressed = ctrl.maybeShow({{}}) === false
                    && !document.getElementById('onboardingModal');
      out.forced = ctrl.maybeShow({{ force: true }}) === true
                && !!document.getElementById('onboardingModal');

      // (3) API path — validation, then probe → v2 CAS create → done.
      document.getElementById('obCardApi').click();
      out.apiStepRendered = !!document.getElementById('obApiUrl')
                         && !!document.getElementById('obApiKey');
      // empty submit → error, no probe
      document.getElementById('obApiGo').click();
      await new Promise(r => setTimeout(r, 0));
      out.emptyBlocked = rec.probeArgs === null
        && document.getElementById('obApiStatus').style.display !== 'none';
      // filled submit
      document.getElementById('obApiUrl').value = 'api.deepseek.com';
      document.getElementById('obApiKey').value = 'sk-test';
      probeResult = {{
        ok: true,
        model_count: 2,
        credential_id: 'deepseek-credential',
        provider_bundle: {{
          provider: {{ provider_id: 'deepseek', name: 'DeepSeek', scope: 'owner' }},
          provider_access: {{ provider_access_id: 'deepseek-access', provider_id: 'deepseek' }},
          connections: [{{ connection_id: 'deepseek-connection' }}],
          credentials: [{{ credential_id: 'deepseek-credential' }}],
          offerings: [{{ offering_id: 'chat' }}, {{ offering_id: 'reasoner' }}],
          deployments: [], creators: [], models: [],
        }},
      }};
      document.getElementById('obApiGo').click();
      await new Promise(r => setTimeout(r, 10));
      out.schemeNormalized = rec.probeArgs
        && rec.probeArgs.url === 'https://api.deepseek.com';
      const create = rec.createPayload;
      out.v2Created = !!(create && create.revision === 7
        && create.bundle.provider.provider_id === 'deepseek'
        && create.bundle.credential_secrets['deepseek-credential'] === 'sk-test'
        && create.bundle.offerings.length === 2);
      out.doneStep = !!document.getElementById('obStart');
      out.repopulated = rec.repopulate === 1;
      if (document.getElementById('obStart')) {{
        document.getElementById('obStart').click();
      }}

      // (4) API path failure → error shown, NOTHING persisted.
      if (document.getElementById('obCloseX')) {{
        document.getElementById('obCloseX').click();
      }}
      ctrl.maybeShow({{ force: true }});
      if (!document.getElementById('obCardApi')) {{
        throw new Error('wizard did not reopen for block (4)');
      }}
      document.getElementById('obCardApi').click();
      document.getElementById('obApiUrl').value = 'https://bad.example.com';
      document.getElementById('obApiKey').value = 'sk-x';
      probeResult = {{ ok: false, error: 'unauthorized' }};
      rec.createPayload = null;
      document.getElementById('obApiGo').click();
      await new Promise(r => setTimeout(r, 10));
      out.failureShown = document.getElementById('obApiStatus')
        .textContent.includes('onboard.apiProbeFailed');
      out.nothingPersisted = rec.createPayload === null;
      document.getElementById('obCloseX').click();

      // (5) OAuth path — one click = close + mark + handoff + auto-kick.
      ctrl.maybeShow({{ force: true }});
      document.getElementById('obCardOauth').click();
      out.oauthStepRendered = !!document.getElementById('obCardClaude')
                           && !!document.getElementById('obCardCodex');
      localStorage.removeItem('tofu_onboarding_v1_done');
      document.getElementById('obCardClaude').click();
      out.handoffClosed = !document.getElementById('onboardingModal');
      out.handoffMarked = localStorage.getItem('tofu_onboarding_v1_done') === '1';
      out.handoffOpenedSettings = rec.openSettings === 1;
      out.handoffTab = rec.switchTab;
      out.handoffLogin = rec.oauthLogin;

      console.log(JSON.stringify(out));
    }})().catch(e => {{ console.error(e); process.exit(1); }});
""")


def _run(neuter=None) -> dict:
    bundle = _bundle_surface(neuter=neuter)
    script = HARNESS.format(bundle_json=json.dumps(bundle))
    proc = subprocess.run([_node()], input=script, cwd=ROOT,
                          capture_output=True, text=True)
    assert proc.returncode == 0, f'node failed: {proc.stderr[:1500]}'
    return json.loads(proc.stdout.strip().splitlines()[-1])


# ══════════════════════════════════════════════════════════════════
#  Behavioural
# ══════════════════════════════════════════════════════════════════

def test_first_call_renders_the_chooser_with_the_e2e_contract():
    out = _run()
    assert out['tookOver'] is True
    assert out['overlayContract'], (
        'the wizard overlay must be `.modal-overlay open` — '
        'tests/conftest.py::_dismiss_onboarding_modals strips exactly that '
        'selector on keyless test servers; any other class resurrects the '
        '12-failure click-interception class')
    assert out['chooserCards'], 'the chooser must offer both paths'
    assert out['noDuplicate'], 'a second entry duplicated the modal'


def test_dismissal_flag_suppresses_and_force_bypasses():
    out = _run()
    assert out['skipClosed'] and out['skipMarked'], (
        'skipping must close the wizard AND remember it — otherwise a '
        'keyless server re-nags on every reload')
    assert out['suppressed'], 'the dismissal flag did not suppress a re-show'
    assert out['forced'], (
        '?setup=1 from bootstrap must bypass the flag — that redirect is an '
        'explicit setup intent')


def test_api_path_probes_creates_v2_access_and_finishes():
    out = _run()
    assert out['apiStepRendered']
    assert out['emptyBlocked'], (
        'an empty submit reached the probe — validation must block first')
    assert out['schemeNormalized'], (
        'a scheme-less Base URL was not normalized to https://')
    assert out['v2Created'], (
        'the probe draft and credential must cross the owner-scoped v2 '
        'ProviderAccess CAS boundary')
    assert out['doneStep'], 'the success step never rendered'
    assert out['repopulated'], (
        'the toolbar dropdown was not refreshed — the new models stay '
        'invisible until a manual reload')


def test_api_path_failure_persists_nothing():
    out = _run()
    assert out['failureShown'], 'a failed probe surfaced no error'
    assert out['nothingPersisted'], (
        'a FAILED probe still created ProviderAccess state')


def test_oauth_path_hands_off_to_the_existing_surface():
    out = _run()
    assert out['oauthStepRendered']
    assert out['handoffClosed'] and out['handoffMarked'], (
        'the handoff must close the wizard and count as engagement')
    assert out['handoffOpenedSettings'], 'Settings never opened'
    assert out['handoffTab'] == 'oauth', (
        f"handoff landed on tab {out['handoffTab']!r}, expected 'oauth'")
    assert out['handoffLogin'] == 'claude', (
        "the login was not auto-kicked — the wizard's one click must be "
        "the only click before the provider's own auth page")


# ══════════════════════════════════════════════════════════════════
#  Static ratchets
# ══════════════════════════════════════════════════════════════════

def test_R1_boot_trigger_delegates_to_the_wizard_with_fallback():
    src = TOOLBAR_JS.read_text(encoding='utf-8')
    assert 'runtimeScope.maybeShowOnboarding({ force: fromBootstrap })' in src, (
        '_maybeAutoOpenSettings no longer enters the wizard on a keyless / '
        'bootstrap boot — the wizard would never show')
    assert re.search(r"typeof runtimeScope\.maybeShowOnboarding === 'function'", src), (
        'the delegation must be typeof-guarded (stale-bundle tolerance)')
    assert 'openSettings()' in src, (
        'the legacy open-Settings fallback was removed — a stale bundle '
        'would leave a fresh install with NO guidance at all')


def test_R2_every_wizard_string_is_translated():
    locales = [json.loads((LOCALE_DIR / f'{lang}.json').read_text(encoding='utf-8'))
               for lang in ('zh', 'en')]
    combined = (
        ONBOARD_INDEX.read_text(encoding='utf-8')
        + '\n'
        + ONBOARD_VIEW.read_text(encoding='utf-8')
    )
    keys = set(re.findall(r'onboard\.[A-Za-z]+', combined))
    assert len(keys) >= 20, f'suspiciously few keys found: {sorted(keys)}'
    for key in sorted(keys):
        assert all(key in locale for locale in locales), (
            f'{key!r} is not defined in both locales — it would render as the '
            f'literal key')


def test_R3_wizard_is_lazy_surface_and_not_raw_in_the_shell():
    assert 'onboarding.js' not in runtime_section_names(), (
        'onboarding.js must stay migrated out of eager app-runtime.js')
    app_src = APPLICATION_TS.read_text(encoding='utf-8')
    assert "import('./surfaces/onboarding')" in app_src
    html = INDEX_HTML.read_text(encoding='utf-8')
    assert 'static/js/onboarding.js' not in html
    assert '<!-- TOFU_APP_ASSETS -->' in html


# ══════════════════════════════════════════════════════════════════
#  NEUTER
# ══════════════════════════════════════════════════════════════════

def test_NEUTER_provider_access_create_removed():
    """Cut the persist call → the done step must collapse AND pin 3 goes red."""
    out = _run(lambda s: s.replace(
        '      const created = await ports.createProvider(bundle, revision);\n',
        '      const created = null as { ok?: boolean; error?: string } | null; /* NEUTERED */\n',
    ))
    assert not out['v2Created'], 'NEUTER did not cut the persist'
    assert out['chooserCards'], 'unrelated pins must stay green'


def test_NEUTER_oauth_handoff_delegation_removed():
    """Cut the tab switch → the handoff must go dead."""
    out = _run(lambda s: s.replace(
        "    ports.switchSettingsTab?.('oauth');\n",
        '    /* NEUTERED */\n',
    ))
    assert out['handoffTab'] != 'oauth', 'NEUTER did not cut the tab switch'
    assert out['handoffOpenedSettings'], 'the Settings open must survive'


if __name__ == '__main__':
    import sys
    sys.exit(pytest.main([__file__, '-v']))
