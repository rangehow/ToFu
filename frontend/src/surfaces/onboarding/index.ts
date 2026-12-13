/**
 * Responsibility: lazy declarative lit-html surface owner for the first-run
 * onboarding wizard (API key probe + v2 ProviderAccess CAS creation or OAuth
 * settings handoff). Preserves `.modal-overlay.open` E2E dismissal contract.
 * Entry points: OnboardingSurface, createOnboardingController, openOnboardingSurface.
 * Dependencies: ../runtime, ./view, ../../i18n, ../../feature-registry.
 */
import '../../styles/application/07-settings-providers-onboarding.css';
import { t as defaultT } from '../../i18n';
import { getFeatureBinding } from '../../feature-registry';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderOnboardingModal,
  type OnboardingState,
  type OnboardingStep,
  type OnboardingViewPorts,
} from './view';

export const ONBOARD_DISMISS_KEY = 'tofu_onboarding_v1_done';

export interface OnboardingProbeResponse {
  ok?: boolean;
  error?: string;
  model_count?: number;
  credential_id?: string;
  provider_bundle?: {
    provider?: { provider_id?: string; name?: string; scope?: string };
    offerings?: unknown[];
    credential_secrets?: Record<string, string>;
    [key: string]: unknown;
  };
}

export interface OnboardingPorts {
  t?: (key: string, vars?: Record<string, string | number>) => string;
  storage?: Pick<Storage, 'getItem' | 'setItem'> | null;
  doc?: Document;
  probeProvider(baseUrl: string, apiKey: string): Promise<OnboardingProbeResponse | null>;
  getModelRouting(): Promise<{ revision?: number } | null>;
  createProvider(bundle: Record<string, unknown>, revision: number): Promise<{ ok?: boolean; error?: string } | null>;
  repopulateModels?(): void;
  openSettings?(): boolean | void;
  switchSettingsTab?(tab: string): void;
  startOAuthLogin?(provider: 'claude' | 'codex'): void;
}

export const OnboardingSurface = defineSurface<OnboardingState, OnboardingViewPorts>({
  id: 'onboarding',
  owner: 'frontend/src/surfaces/onboarding/index.ts',
  render: renderOnboardingModal,
  setup(host, ports, signal) {
    host.addEventListener(
      'click',
      (event: MouseEvent) => {
        if (event.target === host) ports.onClose();
      },
      { signal },
    );
    host.ownerDocument.addEventListener(
      'keydown',
      (event: KeyboardEvent) => {
        if (event.key === 'Escape') ports.onClose();
      },
      { signal },
    );
  },
});

export function createOnboardingController(ports: OnboardingPorts) {
  const fallbackT = defaultT as (key: string, vars?: Record<string, string | number>) => string;
  const translate = ports.t || ((key: string, vars?: Record<string, string | number>) => fallbackT(key, vars));
  const doc = ports.doc || document;
  const storage = ports.storage !== undefined ? ports.storage : (() => {
    try { return window.localStorage; } catch { return null; }
  })();

  let overlay: HTMLElement | null = null;
  let handle: SurfaceHandle<OnboardingState> | null = null;
  let state: OnboardingState = initialState();

  function initialState(): OnboardingState {
    return {
      step: 'choose',
      baseUrl: '',
      apiKey: '',
      submitting: false,
      status: null,
      doneProviderName: '',
      doneModelCount: 0,
    };
  }

  function isDismissed(): boolean {
    try { return storage?.getItem(ONBOARD_DISMISS_KEY) === '1'; }
    catch { return false; }
  }

  function markDismissed(): void {
    try { storage?.setItem(ONBOARD_DISMISS_KEY, '1'); }
    catch { /* private mode — wizard simply reappears next load */ }
  }

  function repaint(): void {
    handle?.update({ ...state });
  }

  function close(): void {
    if (handle) {
      handle.dispose();
      handle = null;
    }
    if (overlay) {
      overlay.remove();
      overlay = null;
    }
    markDismissed();
  }

  function selectStep(step: OnboardingStep): void {
    state = { ...state, step, status: null, submitting: false };
    repaint();
    if (step === 'api') {
      queueMicrotask(() => {
        doc.getElementById('obApiUrl')?.focus();
      });
    }
  }

  async function submitApi(): Promise<void> {
    if (state.submitting) return;
    const urlInput = doc.getElementById('obApiUrl') as HTMLInputElement | null;
    const keyInput = doc.getElementById('obApiKey') as HTMLInputElement | null;
    let baseUrl = (urlInput ? urlInput.value : state.baseUrl).trim();
    const apiKey = (keyInput ? keyInput.value : state.apiKey).trim();

    if (!baseUrl || !apiKey) {
      state = {
        ...state,
        baseUrl,
        apiKey,
        status: { kind: 'error', message: translate('onboard.apiFillBoth') },
      };
      repaint();
      return;
    }

    if (!baseUrl.startsWith('http://') && !baseUrl.startsWith('https://')) {
      baseUrl = `https://${baseUrl}`;
    }

    state = {
      ...state,
      baseUrl,
      apiKey,
      submitting: true,
      status: { kind: 'loading', message: translate('onboard.apiProbing') },
    };
    repaint();

    try {
      const data = await ports.probeProvider(baseUrl, apiKey);
      if (!data || !data.ok) {
        state = {
          ...state,
          submitting: false,
          status: { kind: 'error', message: translate('onboard.apiProbeFailed', { msg: data?.error || 'network' }) },
        };
        repaint();
        return;
      }

      const rawBundle = data.provider_bundle;
      const credentialId = data.credential_id;
      if (!rawBundle || !credentialId || !rawBundle.provider) {
        state = {
          ...state,
          submitting: false,
          status: { kind: 'error', message: translate('onboard.apiProbeFailed', { msg: 'invalid provider draft' }) },
        };
        repaint();
        return;
      }

      const bundle = JSON.parse(JSON.stringify(rawBundle)) as Record<string, unknown> & {
        provider: { name?: string };
        offerings?: unknown[];
        credential_secrets?: Record<string, string>;
      };
      bundle.credential_secrets = { [credentialId]: apiKey };

      const authority = await ports.getModelRouting();
      const revision = Number(authority?.revision);
      if (!Number.isInteger(revision) || revision < 0) {
        state = {
          ...state,
          submitting: false,
          status: { kind: 'error', message: translate('onboard.apiSaveFailed', { msg: 'routing authority unavailable' }) },
        };
        repaint();
        return;
      }

      const created = await ports.createProvider(bundle, revision);
      if (!created || !created.ok) {
        state = {
          ...state,
          submitting: false,
          status: { kind: 'error', message: translate('onboard.apiSaveFailed', { msg: created?.error || 'unknown' }) },
        };
        repaint();
        return;
      }

      ports.repopulateModels?.();
      state = {
        ...state,
        step: 'apiDone',
        submitting: false,
        status: null,
        doneProviderName: bundle.provider.name || '',
        doneModelCount: Number(data.model_count || (bundle.offerings || []).length),
      };
      repaint();
    } catch (error) {
      const msg = error instanceof Error ? error.message : String(error);
      state = {
        ...state,
        submitting: false,
        status: { kind: 'error', message: translate('onboard.apiProbeFailed', { msg }) },
      };
      repaint();
    }
  }

  function startOAuth(provider: 'claude' | 'codex'): void {
    close();
    if (!ports.openSettings || ports.openSettings() === false) return;
    ports.switchSettingsTab?.('oauth');
    ports.startOAuthLogin?.(provider);
  }

  const viewPorts: OnboardingViewPorts = {
    t: translate,
    onClose: close,
    onSelectStep: selectStep,
    onBaseUrlInput: value => { state = { ...state, baseUrl: value }; },
    onApiKeyInput: value => { state = { ...state, apiKey: value }; },
    onApiSubmit: () => { void submitApi(); },
    onStartOAuth: startOAuth,
  };

  function maybeShow(opts?: { force?: boolean }): boolean {
    if (!opts?.force && isDismissed()) return false;
    if (doc.getElementById('onboardingModal')) return true;

    state = initialState();
    overlay = doc.createElement('div');
    overlay.id = 'onboardingModal';
    // E2E contract: packages/tofu-server/tests strips `.open`
    // from `.modal-overlay.open` on keyless test servers.
    overlay.className = 'modal-overlay open';
    doc.body.appendChild(overlay);
    handle = OnboardingSurface.mount(overlay, state, viewPorts);
    return true;
  }

  return { maybeShow, close, submitApi };
}

let activeController: ReturnType<typeof createOnboardingController> | null = null;

function runtimePorts(): OnboardingPorts {
  const api = getFeatureBinding('Api') as {
    providers?: { probe(url: string, key: string, mp: string): Promise<OnboardingProbeResponse | null> };
    modelRouting?: {
      get(): Promise<{ revision?: number } | null>;
      createProvider(bundle: Record<string, unknown>, revision: number): Promise<{ ok?: boolean; error?: string } | null>;
    };
  } | undefined;
  return {
    probeProvider: (baseUrl, apiKey) =>
      api?.providers ? api.providers.probe(baseUrl, apiKey, '') : Promise.resolve(null),
    getModelRouting: () =>
      api?.modelRouting ? api.modelRouting.get() : Promise.resolve(null),
    createProvider: (bundle, revision) =>
      api?.modelRouting ? api.modelRouting.createProvider(bundle, revision) : Promise.resolve(null),
    repopulateModels: () => {
      const fn = getFeatureBinding('_loadServerConfigAndPopulate');
      if (typeof fn === 'function') (fn as () => void)();
    },
    openSettings: () => {
      const fn = getFeatureBinding('openSettings');
      if (typeof fn !== 'function') return false;
      (fn as () => void)();
      return true;
    },
    switchSettingsTab: (tab: string) => {
      const fn = getFeatureBinding('switchSettingsTab');
      if (typeof fn === 'function') (fn as (name: string) => void)(tab);
    },
    startOAuthLogin: (provider: 'claude' | 'codex') => {
      const fn = getFeatureBinding('_oauthLogin');
      if (typeof fn === 'function') (fn as (name: string) => void)(provider);
    },
  };
}

export function openOnboardingSurface(opts?: { force?: boolean }): boolean {
  if (!activeController) activeController = createOnboardingController(runtimePorts());
  return activeController.maybeShow(opts);
}

export function closeOnboardingSurface(): void {
  if (activeController) {
    activeController.close();
    return;
  }
  try { window.localStorage.setItem(ONBOARD_DISMISS_KEY, '1'); } catch { /* private mode */ }
  document.getElementById('onboardingModal')?.remove();
}
