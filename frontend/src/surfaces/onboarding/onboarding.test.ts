// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import {
  createOnboardingController,
  GEMINI_OPENAI_BASE_URL,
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

  it('enforces overlay contract, dismissal/force flags, real-backend API CAS create, failure isolation, and OAuth handoff', async () => {
    let probeResult: OnboardingProbeResponse = { ok: false, error: 'network' };
    const probeProvider = vi.fn(async () => probeResult);
    const getModelRouting = vi.fn(async () => ({ revision: 7 }));
    const createProvider = vi.fn(async (_bundle: Record<string, unknown>, _revision: number) => ({
      provider: { provider_id: 'deepseek', name: 'DeepSeek' },
      revision: 8,
    }));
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
    expect(document.getElementById('obCardGemini')).not.toBeNull();
    expect(document.getElementById('obCardLocal')).not.toBeNull();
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

    // 3. API path: empty blocked, scheme normalized, real backend probe (no ok field) -> envelope secret -> CAS create -> apiDone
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
      listed_model_count: 2,
      provider_bundle: {
        provider: { provider_id: 'deepseek', name: 'DeepSeek', scope: 'owner' },
        credentials: [{ credential_id: 'deepseek-credential', kind: 'api_key' }],
        connections: [{ connection_id: 'conn-1', extra_headers: {} }],
        credential_extra_headers: { 'X-Custom': '1' },
        offerings: [{ offering_id: 'chat' }, { offering_id: 'reasoner' }],
      },
    };
    document.getElementById('obApiGo')!.click();
    await flush();

    expect(probeProvider).toHaveBeenCalledWith('https://api.deepseek.com', 'sk-test');
    expect(createProvider).toHaveBeenCalledTimes(1);
    const [createdBundle, createdRevision] = createProvider.mock.calls[0] as [Record<string, unknown>, number];
    expect(createdRevision).toBe(7);
    expect(createdBundle.credential_extra_headers).toBeUndefined();
    const secretJson = JSON.parse((createdBundle.credential_secrets as Record<string, string>)['deepseek-credential']);
    expect(secretJson).toEqual({
      format: 'tofu.credential-secret/v1',
      api_key: 'sk-test',
      oauth: '',
      extra_headers: {},
    });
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
    expect(document.getElementById('obCardGeminiOauth')).not.toBeNull();
    expect(document.getElementById('obCardClaude')).not.toBeNull();
    expect(document.getElementById('obCardCodex')).not.toBeNull();
    document.getElementById('obCardClaude')!.click();
    expect(document.getElementById('onboardingModal')).toBeNull();
    expect(localStorage.getItem(ONBOARD_DISMISS_KEY)).toBe('1');
    expect(openSettings).toHaveBeenCalledTimes(1);
    expect(switchSettingsTab).toHaveBeenCalledWith('oauth');
    expect(startOAuthLogin).toHaveBeenCalledWith('claude');
  });

  it('supports Google Gemini OAuth (Antigravity) and AI Studio Free Tier key onboarding', async () => {
    const getAntigravityStatus = vi.fn(async () => ({ state: 'missing_cli' as const }));
    const installAntigravity = vi.fn(async () => ({ provider: 'antigravity', status: 'installed' as const }));
    const loginAntigravity = vi.fn(async () => ({
      state: 'ready' as const,
      models: [{ id: 'gemini-3.1-pro', name: 'Gemini 3.1 Pro' }, { id: 'veo-3.1', name: 'Veo 3.1' }],
    }));
    const probeProvider = vi.fn(async () => ({
      model_count: 5,
      provider_bundle: {
        provider: { provider_id: 'google', name: 'Google Gemini' },
        credentials: [{ credential_id: 'cred-gemini', kind: 'api_key' }],
        offerings: [{ offering_id: 'o1' }],
      },
    }));
    const getModelRouting = vi.fn(async () => ({ revision: 3 }));
    const createProvider = vi.fn(async () => ({ provider: { provider_id: 'google' }, revision: 4 }));
    const repopulateModels = vi.fn();

    const ctrl = createOnboardingController({
      t: (k, vars) => (vars ? `${k}|${JSON.stringify(vars)}` : k),
      probeProvider,
      getModelRouting,
      createProvider,
      getAntigravityStatus,
      installAntigravity,
      loginAntigravity,
      repopulateModels,
    });

    ctrl.maybeShow({ force: true });
    document.getElementById('obCardGemini')!.click();
    await flush();
    expect(getAntigravityStatus).toHaveBeenCalledTimes(1);

    // 1-click install + Google OAuth sign-in
    const oauthGo = document.getElementById('obGeminiOauthGo') as HTMLButtonElement;
    expect(oauthGo).not.toBeNull();
    oauthGo.click();
    await flush();
    expect(installAntigravity).toHaveBeenCalledTimes(1);
    expect(loginAntigravity).toHaveBeenCalledTimes(1);
    expect(repopulateModels).toHaveBeenCalledTimes(1);
    expect(document.getElementById('obStart')).not.toBeNull();

    // Also verify Google AI Studio Free Key quick connect
    ctrl.close();
    ctrl.maybeShow({ force: true });
    document.getElementById('obCardGemini')!.click();
    await flush();
    const geminiInput = document.getElementById('obGeminiKey') as HTMLInputElement;
    geminiInput.value = 'AIza-free-key';
    geminiInput.dispatchEvent(new Event('input', { bubbles: true }));
    document.getElementById('obGeminiStudioGo')!.click();
    await flush();
    expect(probeProvider).toHaveBeenCalledWith(GEMINI_OPENAI_BASE_URL, 'AIza-free-key');
    expect(createProvider).toHaveBeenCalledTimes(1);
    expect(document.getElementById('obStart')).not.toBeNull();
  });

  it('auto-probes Local & Free pools (OpenCode Free + Ollama keyless connect)', async () => {
    const getOpencodeStatus = vi.fn(async () => ({
      state: 'ready' as const,
      models: [{ id: 'opencode/free-1', name: 'Free 1', free: true }],
    }));
    const discoverLocalPools = vi.fn(async () => ({
      candidates: [
        {
          id: 'discover-ollama',
          category: 'compute',
          subtype: 'local_llm_serve',
          name: 'Ollama',
          provider: 'ollama',
          endpoint: 'http://127.0.0.1:11434/v1',
          detail: 'Local Ollama runtime',
          already_registered: false,
        },
        {
          id: 'discover-docker',
          category: 'compute',
          subtype: 'docker_daemon',
          name: 'Docker',
          provider: 'docker',
          endpoint: 'unix:///var/run/docker.sock',
        },
      ],
    }));
    const probeProvider = vi.fn(async () => ({
      model_count: 3,
      provider_bundle: {
        provider: { provider_id: 'ollama', name: 'Ollama' },
        credentials: [
          { credential_id: 'local-id', kind: 'local_identity' },
          { credential_id: 'placeholder-key', kind: 'api_key' },
        ],
        offerings: [{ offering_id: 'qwen3' }],
      },
    }));
    const getModelRouting = vi.fn(async () => ({ revision: 11 }));
    const createProvider = vi.fn(async (_b: Record<string, unknown>, _r: number) => ({
      provider: { provider_id: 'ollama' },
      revision: 12,
    }));
    const repopulateModels = vi.fn();

    const ctrl = createOnboardingController({
      t: (k, vars) => (vars ? `${k}|${JSON.stringify(vars)}` : k),
      probeProvider,
      getModelRouting,
      createProvider,
      getOpencodeStatus,
      discoverLocalPools,
      repopulateModels,
    });

    ctrl.maybeShow({ force: true });
    document.getElementById('obCardLocal')!.click();
    await flush();

    // OpenCode ready button + Ollama discovered row (Docker filtered out)
    expect(document.getElementById('obOpencodeUse')).not.toBeNull();
    const ollamaBtn = document.querySelector('[data-connect-local="discover-ollama"]') as HTMLButtonElement;
    expect(ollamaBtn).not.toBeNull();
    expect(document.querySelector('[data-connect-local="discover-docker"]')).toBeNull();

    // 1-click keyless connect strips placeholder api_key credential and succeeds
    ollamaBtn.click();
    await flush();
    expect(probeProvider).toHaveBeenCalledWith('http://127.0.0.1:11434/v1', '');
    expect(createProvider).toHaveBeenCalledTimes(1);
    const [bundle] = createProvider.mock.calls[0] as [Record<string, unknown>, number];
    expect(bundle.credential_secrets).toBeUndefined();
    expect((bundle.credentials as Array<{ kind: string }>).map((c) => c.kind)).toEqual(['local_identity']);
    expect(repopulateModels).toHaveBeenCalledTimes(1);
    expect(document.getElementById('obStart')).not.toBeNull();
  });

  it('normalizes scheme-less loopback URLs to http:// before keyless validation', async () => {
    const probeProvider = vi.fn(async () => ({
      model_count: 2,
      provider_bundle: {
        provider: { provider_id: 'local-ollama', name: 'Ollama' },
        credentials: [{ credential_id: 'local-id', kind: 'local_identity' }],
        offerings: [{ offering_id: 'qwen3' }],
      },
    }));
    const getModelRouting = vi.fn(async () => ({ revision: 1 }));
    const createProvider = vi.fn(async () => ({ provider: { provider_id: 'local-ollama' }, revision: 2 }));

    const ctrl = createOnboardingController({
      t: (k) => k,
      probeProvider,
      getModelRouting,
      createProvider,
      repopulateModels: vi.fn(),
    });
    ctrl.maybeShow({ force: true });
    document.getElementById('obCardApi')!.click();
    await flush();

    const baseInput = document.getElementById('obApiUrl') as HTMLInputElement;
    baseInput.value = '127.0.0.1:11434/v1';
    baseInput.dispatchEvent(new Event('input', { bubbles: true }));
    // Leave API key blank — loopback host must allow keyless probe over http://
    document.getElementById('obApiGo')!.click();
    await flush();
    expect(probeProvider).toHaveBeenCalledWith('http://127.0.0.1:11434/v1', '');
  });
});
