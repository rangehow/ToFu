// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import {
  createOnboardingController,
  ONBOARD_DISMISS_KEY,
  type OnboardingPorts,
  type OnboardingProbeResponse,
} from './index';

function flush(): Promise<void> {
  return new Promise(resolve => setTimeout(resolve, 0));
}

describe('OnboardingSurface', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    localStorage.clear();
  });

  it('enforces overlay contract, dismissal/force flags, API CAS create, failure isolation, and OAuth handoff', async () => {
    let probeResult: OnboardingProbeResponse = { ok: false, error: 'network' };
    const probeProvider = vi.fn(async () => probeResult);
    const getModelRouting = vi.fn(async () => ({ revision: 7 }));
    const createProvider = vi.fn(async (_bundle: Record<string, unknown>, _revision: number) => ({ ok: true }));
    const repopulateModels = vi.fn();
    const openSettings = vi.fn();
    const switchSettingsTab = vi.fn();
    const startOAuthLogin = vi.fn();

    const ports: OnboardingPorts = {
      t: (k, vars) => (vars ? `${k}|${JSON.stringify(vars)}` : k),
      probeProvider,
      getModelRouting,
      createProvider,
      repopulateModels,
      openSettings,
      switchSettingsTab,
      startOAuthLogin,
    };

    const ctrl = createOnboardingController(ports);

    // 1. First call mounts `.modal-overlay.open` with provenance and avoids duplicates
    expect(ctrl.maybeShow()).toBe(true);
    const overlay = document.getElementById('onboardingModal')!;
    expect(overlay.classList.contains('modal-overlay')).toBe(true);
    expect(overlay.classList.contains('open')).toBe(true);
    expect(overlay.dataset.surface).toBe('onboarding');
    expect(overlay.dataset.surfaceOwner).toBe('frontend/src/surfaces/onboarding/index.ts');
    expect(getMountedSurfaces().some(entry => entry.id === 'onboarding')).toBe(true);
    expect(document.getElementById('obCardApi')).not.toBeNull();
    expect(document.getElementById('obCardOauth')).not.toBeNull();
    ctrl.maybeShow();
    expect(document.querySelectorAll('#onboardingModal').length).toBe(1);

    // 2. Skip marks dismissal; subsequent non-forced call suppresses; force bypasses
    document.getElementById('obSkip')!.click();
    expect(document.getElementById('onboardingModal')).toBeNull();
    expect(localStorage.getItem(ONBOARD_DISMISS_KEY)).toBe('1');
    expect(getMountedSurfaces().some(entry => entry.id === 'onboarding')).toBe(false);
    expect(ctrl.maybeShow()).toBe(false);
    expect(ctrl.maybeShow({ force: true })).toBe(true);

    // 3. API path: empty blocked, scheme normalized, probe -> CAS create -> apiDone + repopulate
    document.getElementById('obCardApi')!.click();
    expect(document.getElementById('obApiUrl')).not.toBeNull();
    expect(document.getElementById('obApiKey')).not.toBeNull();

    document.getElementById('obApiGo')!.click();
    await flush();
    expect(probeProvider).not.toHaveBeenCalled();
    expect((document.getElementById('obApiStatus') as HTMLElement).style.display).toBe('block');

    const urlEl = document.getElementById('obApiUrl') as HTMLInputElement;
    const keyEl = document.getElementById('obApiKey') as HTMLInputElement;
    urlEl.value = 'api.deepseek.com';
    urlEl.dispatchEvent(new Event('input', { bubbles: true }));
    keyEl.value = 'sk-test';
    keyEl.dispatchEvent(new Event('input', { bubbles: true }));

    probeResult = {
      ok: true,
      model_count: 2,
      credential_id: 'deepseek-credential',
      provider_bundle: {
        provider: { provider_id: 'deepseek', name: 'DeepSeek', scope: 'owner' },
        offerings: [{ offering_id: 'chat' }, { offering_id: 'reasoner' }],
      },
    };
    document.getElementById('obApiGo')!.click();
    await flush();

    expect(probeProvider).toHaveBeenCalledWith('https://api.deepseek.com', 'sk-test');
    expect(createProvider).toHaveBeenCalledTimes(1);
    const [createdBundle, createdRevision] = createProvider.mock.calls[0] as [Record<string, unknown>, number];
    expect(createdRevision).toBe(7);
    expect((createdBundle.credential_secrets as Record<string, string>)['deepseek-credential']).toBe('sk-test');
    expect(repopulateModels).toHaveBeenCalledTimes(1);
    expect(document.getElementById('obStart')).not.toBeNull();
    document.getElementById('obStart')!.click();
    expect(document.getElementById('onboardingModal')).toBeNull();

    // 4. API failure surfaces error and persists nothing
    createProvider.mockClear();
    ctrl.maybeShow({ force: true });
    document.getElementById('obCardApi')!.click();
    (document.getElementById('obApiUrl') as HTMLInputElement).value = 'https://bad.example.com';
    (document.getElementById('obApiKey') as HTMLInputElement).value = 'sk-x';
    probeResult = { ok: false, error: 'unauthorized' };
    document.getElementById('obApiGo')!.click();
    await flush();
    expect(document.getElementById('obApiStatus')!.textContent).toContain('onboard.apiProbeFailed');
    expect(createProvider).not.toHaveBeenCalled();

    // Escape closes cleanly
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    expect(document.getElementById('onboardingModal')).toBeNull();

    // 5. OAuth path closes, marks dismissed, opens Settings -> oauth, and kicks login
    localStorage.removeItem(ONBOARD_DISMISS_KEY);
    ctrl.maybeShow({ force: true });
    document.getElementById('obCardOauth')!.click();
    expect(document.getElementById('obCardClaude')).not.toBeNull();
    expect(document.getElementById('obCardCodex')).not.toBeNull();
    document.getElementById('obCardClaude')!.click();
    expect(document.getElementById('onboardingModal')).toBeNull();
    expect(localStorage.getItem(ONBOARD_DISMISS_KEY)).toBe('1');
    expect(openSettings).toHaveBeenCalledTimes(1);
    expect(switchSettingsTab).toHaveBeenCalledWith('oauth');
    expect(startOAuthLogin).toHaveBeenCalledWith('claude');
  });
});
