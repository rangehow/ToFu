/**
 * Responsibility: lazy declarative lit-html surface owner for the Day-1
 * onboarding wizard (Google Gemini OAuth / AI Studio Free Tier, Local & Free
 * Pool auto-discovery for OpenCode/Ollama/LM Studio, API key probe + v2
 * ProviderAccess CAS creation, and OAuth settings handoff). Preserves
 * `.modal-overlay.open` E2E dismissal contract.
 * Entry points: OnboardingSurface, createOnboardingController, openOnboardingSurface.
 * Dependencies: ../runtime, ./view, ../../i18n, ../../feature-registry.
 */
import '../../styles/application/07-settings-providers-onboarding.css';
import { safeDeepClone } from '../../core/value-guards';
import { t as defaultT } from '../../i18n';
import { getFeatureBinding } from '../../feature-registry';
import { attachLazyEndpoints } from '../../api/endpoint-registry/attach';
import type { EndpointPorts } from '../../api/endpoint-registry/contracts';
import {
  createOauthEndpoints,
  type AntigravityInstallResult,
  type AntigravityStatus,
  type OpencodeInstallResult,
  type OpencodeStatus,
} from '../../api/endpoint-registry/oauth';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderOnboardingModal,
  type LocalPoolCandidate,
  type OnboardingState,
  type OnboardingStep,
  type OnboardingViewPorts,
} from './view';

export const ONBOARD_DISMISS_KEY = 'tofu_onboarding_v1_done';
export const GEMINI_OPENAI_BASE_URL = 'https://generativelanguage.googleapis.com/v1beta/openai';

interface ProbeBundleCredential {
  credential_id?: string;
  kind?: string;
  [key: string]: unknown;
}

interface ProbeBundleConnection {
  extra_headers?: Record<string, unknown>;
  [key: string]: unknown;
}

export interface OnboardingProbeResponse {
  ok?: boolean;
  error?: string;
  model_count?: number;
  listed_model_count?: number;
  credential_id?: string;
  provider_bundle?: {
    provider?: { provider_id?: string; name?: string; scope?: string };
    offerings?: unknown[];
    credentials?: ProbeBundleCredential[];
    connections?: ProbeBundleConnection[];
    credential_extra_headers?: Record<string, unknown>;
    credential_secrets?: Record<string, string>;
    [key: string]: unknown;
  };
}

export interface OnboardingDiscoverCandidate {
  id: string;
  category?: string;
  subtype?: string;
  name: string;
  provider?: string;
  endpoint?: string;
  detail?: string;
  already_registered?: boolean;
}

export interface OnboardingPorts {
  t?: (key: string, vars?: Record<string, string | number>) => string;
  storage?: Pick<Storage, 'getItem' | 'setItem'> | null;
  doc?: Document;
  probeProvider(baseUrl: string, apiKey: string): Promise<OnboardingProbeResponse | null>;
  getModelRouting(): Promise<{ revision?: number } | null>;
  createProvider(
    bundle: Record<string, unknown>,
    revision: number,
  ): Promise<{ ok?: boolean; provider?: unknown; revision?: number; error?: string } | null>;
  getAntigravityStatus?(): Promise<AntigravityStatus | null>;
  installAntigravity?(): Promise<AntigravityInstallResult | null>;
  loginAntigravity?(): Promise<AntigravityStatus | null>;
  verifyAntigravity?(): Promise<AntigravityStatus | null>;
  getOpencodeStatus?(): Promise<OpencodeStatus | null>;
  installOpencode?(): Promise<OpencodeInstallResult | null>;
  discoverLocalPools?(): Promise<{ candidates?: OnboardingDiscoverCandidate[] } | null>;
  repopulateModels?(): void;
  openSettings?(): boolean | void;
  switchSettingsTab?(tab: string): void;
  startOAuthLogin?(provider: 'claude' | 'codex'): void;
}

function normalizeProbeUrl(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  if (/^https?:\/\//i.test(trimmed)) return trimmed;
  const hostPart = trimmed.split(/[/?#]/)[0]?.toLowerCase() ?? '';
  const isLoopbackHost = hostPart === 'localhost'
    || hostPart.startsWith('localhost:')
    || hostPart === '127.0.0.1'
    || hostPart.startsWith('127.0.0.1:')
    || hostPart === '[::1]'
    || hostPart.startsWith('[::1]:');
  return `${isLoopbackHost ? 'http' : 'https'}://${trimmed}`;
}

function isLoopbackUrl(raw: string): boolean {
  try {
    const parsed = new URL(raw);
    const host = parsed.hostname.toLowerCase();
    return host === 'localhost' || host === '127.0.0.1' || host === '::1' || host === '[::1]';
  } catch {
    return false;
  }
}

function encodeCredentialSecret(apiKey: string): string {
  return JSON.stringify({
    format: 'tofu.credential-secret/v1',
    api_key: apiKey,
    oauth: '',
    extra_headers: {},
  });
}

function isLocalServeCandidate(cand: OnboardingDiscoverCandidate): boolean {
  if (!cand.endpoint) return false;
  if (cand.subtype === 'local_llm_serve') return true;
  return cand.id === 'discover-ollama'
    || cand.id === 'discover-lmstudio'
    || cand.id === 'discover-vllm';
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
  let disposed = false;

  function initialState(): OnboardingState {
    return {
      step: 'choose',
      baseUrl: '',
      apiKey: '',
      geminiApiKey: '',
      submitting: false,
      status: null,
      doneProviderName: '',
      doneModelCount: 0,
      doneKind: 'api',
      geminiOauthLoading: false,
      geminiOauthState: null,
      geminiOauthModelCount: 0,
      geminiOauthBusy: null,
      localScanning: false,
      opencodeState: null,
      opencodeModelCount: 0,
      opencodeInstalling: false,
      localCandidates: [],
      connectingLocalId: null,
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
    if (!disposed) handle?.update({ ...state });
  }

  function close(): void {
    disposed = true;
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

  async function refreshGeminiOauthStatus(): Promise<void> {
    if (!ports.getAntigravityStatus) {
      state = {
        ...state,
        geminiOauthLoading: false,
        geminiOauthState: 'unsupported',
        geminiOauthModelCount: 0,
      };
      repaint();
      return;
    }
    state = { ...state, geminiOauthLoading: true };
    repaint();
    try {
      const res = await ports.getAntigravityStatus();
      if (disposed) return;
      state = {
        ...state,
        geminiOauthLoading: false,
        geminiOauthState: res?.state ?? 'unavailable',
        geminiOauthModelCount: Array.isArray(res?.models) ? res.models.length : 0,
      };
      repaint();
    } catch {
      if (disposed) return;
      state = {
        ...state,
        geminiOauthLoading: false,
        geminiOauthState: 'unavailable',
        geminiOauthModelCount: 0,
      };
      repaint();
    }
  }

  async function runGeminiOauthAction(): Promise<void> {
    if (state.geminiOauthBusy) return;
    state = { ...state, status: null };
    try {
      if (state.geminiOauthState === 'missing_cli' && ports.installAntigravity) {
        state = {
          ...state,
          geminiOauthBusy: 'install',
          status: { kind: 'loading', message: translate('onboard.geminiOauthInstalling') },
        };
        repaint();
        const installed = await ports.installAntigravity();
        if (disposed) return;
        if (!installed || (installed.status !== 'installed' && installed.status !== 'already')) {
          state = {
            ...state,
            geminiOauthBusy: null,
            status: {
              kind: 'error',
              message: translate('onboard.apiSaveFailed', { msg: installed?.reason || installed?.status || 'install failed' }),
            },
          };
          repaint();
          return;
        }
      }

      if (ports.loginAntigravity) {
        state = {
          ...state,
          geminiOauthBusy: 'login',
          status: { kind: 'loading', message: translate('onboard.geminiOauthLoggingIn') },
        };
        repaint();
        const loginRes = await ports.loginAntigravity();
        if (disposed) return;
        let finalRes = loginRes;
        if (finalRes?.state !== 'ready' && ports.verifyAntigravity) {
          finalRes = await ports.verifyAntigravity();
          if (disposed) return;
        }
        const modelCount = Array.isArray(finalRes?.models) ? finalRes.models.length : 0;
        if (finalRes?.state === 'ready') {
          ports.repopulateModels?.();
          state = {
            ...state,
            geminiOauthBusy: null,
            geminiOauthState: 'ready',
            geminiOauthModelCount: modelCount,
            step: 'apiDone',
            doneKind: 'gemini',
            doneProviderName: 'Google Gemini',
            doneModelCount: modelCount,
            status: null,
          };
          repaint();
          return;
        }
        state = {
          ...state,
          geminiOauthBusy: null,
          geminiOauthState: finalRes?.state ?? 'login_required',
          geminiOauthModelCount: modelCount,
          status: { kind: 'error', message: translate('onboard.geminiOauthNeedLogin') },
        };
        repaint();
      }
    } catch (error) {
      if (disposed) return;
      const msg = error instanceof Error ? error.message : String(error);
      state = {
        ...state,
        geminiOauthBusy: null,
        status: { kind: 'error', message: translate('onboard.apiProbeFailed', { msg }) },
      };
      repaint();
    }
  }

  async function scanLocalPools(): Promise<void> {
    state = { ...state, localScanning: true, status: null };
    repaint();
    const [opencodeRes, discoverRes] = await Promise.all([
      ports.getOpencodeStatus ? ports.getOpencodeStatus().catch(() => null) : Promise.resolve(null),
      ports.discoverLocalPools ? ports.discoverLocalPools().catch(() => null) : Promise.resolve(null),
    ]);
    if (disposed) return;
    const localCandidates: LocalPoolCandidate[] = (discoverRes?.candidates || [])
      .filter(isLocalServeCandidate)
      .map((cand) => ({
        id: cand.id,
        name: cand.name,
        endpoint: cand.endpoint || '',
        detail: cand.detail || cand.provider || '',
        connected: Boolean(cand.already_registered),
      }));
    state = {
      ...state,
      localScanning: false,
      opencodeState: opencodeRes?.state ?? 'unavailable',
      opencodeModelCount: Array.isArray(opencodeRes?.models) ? opencodeRes.models.length : 0,
      localCandidates,
    };
    repaint();
  }

  async function installOpencode(): Promise<void> {
    if (state.opencodeInstalling || !ports.installOpencode) return;
    state = {
      ...state,
      opencodeInstalling: true,
      status: { kind: 'loading', message: translate('onboard.localOpencodeInstalling') },
    };
    repaint();
    try {
      const res = await ports.installOpencode();
      if (disposed) return;
      if (!res || (res.status !== 'installed' && res.status !== 'already')) {
        state = {
          ...state,
          opencodeInstalling: false,
          status: {
            kind: 'error',
            message: translate('onboard.apiSaveFailed', { msg: res?.reason || res?.status || 'install failed' }),
          },
        };
        repaint();
        return;
      }
      const status = ports.getOpencodeStatus ? await ports.getOpencodeStatus().catch(() => null) : null;
      if (disposed) return;
      const modelCount = Array.isArray(status?.models) ? status.models.length : 0;
      ports.repopulateModels?.();
      state = {
        ...state,
        opencodeInstalling: false,
        opencodeState: status?.state ?? 'ready',
        opencodeModelCount: modelCount,
        step: 'apiDone',
        doneKind: 'opencode',
        doneProviderName: 'OpenCode Free',
        doneModelCount: modelCount,
        status: null,
      };
      repaint();
    } catch (error) {
      if (disposed) return;
      const msg = error instanceof Error ? error.message : String(error);
      state = {
        ...state,
        opencodeInstalling: false,
        status: { kind: 'error', message: translate('onboard.apiSaveFailed', { msg }) },
      };
      repaint();
    }
  }

  async function connectViaProbe(
    rawBaseUrl: string,
    rawApiKey: string,
    opts: { doneKind?: 'api' | 'gemini'; allowEmptyKey?: boolean; connectingLocalId?: string | null } = {},
  ): Promise<boolean> {
    if (state.submitting) return false;
    const baseUrl = normalizeProbeUrl(rawBaseUrl);
    const apiKey = rawApiKey.trim();
    const keylessOk = Boolean(opts.allowEmptyKey) || isLoopbackUrl(baseUrl);

    if (!baseUrl || (!apiKey && !keylessOk)) {
      state = {
        ...state,
        status: { kind: 'error', message: translate('onboard.apiFillBoth') },
      };
      repaint();
      return false;
    }

    state = {
      ...state,
      submitting: true,
      connectingLocalId: opts.connectingLocalId ?? null,
      status: { kind: 'loading', message: translate('onboard.apiProbing') },
    };
    repaint();

    try {
      const data = await ports.probeProvider(baseUrl, apiKey);
      if (disposed) return false;
      if (!data || data.ok === false || !data.provider_bundle?.provider) {
        state = {
          ...state,
          submitting: false,
          connectingLocalId: null,
          status: {
            kind: 'error',
            message: translate('onboard.apiProbeFailed', { msg: data?.error || 'network' }),
          },
        };
        repaint();
        return false;
      }

      const rawBundle = data.provider_bundle;
      const bundle = safeDeepClone(rawBundle) as Record<string, unknown> & {
        provider: { name?: string };
        offerings?: unknown[];
        credentials?: ProbeBundleCredential[];
        connections?: ProbeBundleConnection[];
        credential_extra_headers?: Record<string, unknown>;
        credential_secrets?: Record<string, string>;
      };

      // Fold static recipe headers onto connections and delete compile-only mirror field.
      const extraHeaders = bundle.credential_extra_headers;
      if (extraHeaders && typeof extraHeaders === 'object' && Array.isArray(bundle.connections)) {
        for (const conn of bundle.connections) {
          conn.extra_headers = Object.assign({}, conn.extra_headers || {}, extraHeaders);
        }
      }
      delete bundle.credential_extra_headers;

      const secretCredential = (bundle.credentials || []).find((row) => row.kind !== 'local_identity');
      const credentialId = data.credential_id || secretCredential?.credential_id || '';

      if (apiKey) {
        if (!credentialId) {
          state = {
            ...state,
            submitting: false,
            connectingLocalId: null,
            status: { kind: 'error', message: translate('onboard.apiProbeFailed', { msg: 'invalid provider draft' }) },
          };
          repaint();
          return false;
        }
        bundle.credential_secrets = { [credentialId]: encodeCredentialSecret(apiKey) };
      } else {
        // Keyless loopback providers drop non-local placeholder credentials so v2 admission passes cleanly.
        if (Array.isArray(bundle.credentials)) {
          bundle.credentials = bundle.credentials.filter((row) => row.kind === 'local_identity');
        }
        delete bundle.credential_secrets;
      }

      const authority = await ports.getModelRouting();
      if (disposed) return false;
      const revision = Number(authority?.revision);
      if (!Number.isInteger(revision) || revision < 0) {
        state = {
          ...state,
          submitting: false,
          connectingLocalId: null,
          status: { kind: 'error', message: translate('onboard.apiSaveFailed', { msg: 'routing authority unavailable' }) },
        };
        repaint();
        return false;
      }

      const created = await ports.createProvider(bundle, revision);
      if (disposed) return false;
      if (!created || (created.ok === false) || (!created.provider && !created.ok)) {
        state = {
          ...state,
          submitting: false,
          connectingLocalId: null,
          status: { kind: 'error', message: translate('onboard.apiSaveFailed', { msg: created?.error || 'unknown' }) },
        };
        repaint();
        return false;
      }

      ports.repopulateModels?.();
      state = {
        ...state,
        step: 'apiDone',
        submitting: false,
        connectingLocalId: null,
        status: null,
        doneKind: opts.doneKind ?? 'api',
        doneProviderName: bundle.provider.name || '',
        doneModelCount: Number(data.model_count || data.listed_model_count || (bundle.offerings || []).length),
      };
      repaint();
      return true;
    } catch (error) {
      if (disposed) return false;
      const msg = error instanceof Error ? error.message : String(error);
      state = {
        ...state,
        submitting: false,
        connectingLocalId: null,
        status: { kind: 'error', message: translate('onboard.apiProbeFailed', { msg }) },
      };
      repaint();
      return false;
    }
  }

  function selectStep(step: OnboardingStep): void {
    state = { ...state, step, status: null, submitting: false, connectingLocalId: null };
    repaint();
    if (step === 'api') {
      queueMicrotask(() => {
        doc.getElementById('obApiUrl')?.focus();
      });
    } else if (step === 'gemini') {
      void refreshGeminiOauthStatus();
    } else if (step === 'local') {
      void scanLocalPools();
    }
  }

  async function submitApi(): Promise<void> {
    const urlInput = doc.getElementById('obApiUrl') as HTMLInputElement | null;
    const keyInput = doc.getElementById('obApiKey') as HTMLInputElement | null;
    const baseUrl = (urlInput ? urlInput.value : state.baseUrl).trim();
    const apiKey = (keyInput ? keyInput.value : state.apiKey).trim();
    state = { ...state, baseUrl, apiKey };
    await connectViaProbe(baseUrl, apiKey, { doneKind: 'api' });
  }

  async function submitGeminiStudio(): Promise<void> {
    const keyInput = doc.getElementById('obGeminiKey') as HTMLInputElement | null;
    const apiKey = (keyInput ? keyInput.value : state.geminiApiKey).trim();
    state = { ...state, geminiApiKey: apiKey };
    await connectViaProbe(GEMINI_OPENAI_BASE_URL, apiKey, { doneKind: 'gemini' });
  }

  function startOAuth(provider: 'claude' | 'codex' | 'gemini'): void {
    if (provider === 'gemini') {
      selectStep('gemini');
      return;
    }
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
    onGeminiKeyInput: value => { state = { ...state, geminiApiKey: value }; },
    onApiSubmit: () => { void submitApi(); },
    onGeminiStudioSubmit: () => { void submitGeminiStudio(); },
    onGeminiOAuthAction: () => { void runGeminiOauthAction(); },
    onGeminiOAuthDone: () => {
      ports.repopulateModels?.();
      state = {
        ...state,
        step: 'apiDone',
        doneKind: 'gemini',
        doneProviderName: 'Google Gemini',
        doneModelCount: state.geminiOauthModelCount,
        status: null,
      };
      repaint();
    },
    onRescanLocal: () => { void scanLocalPools(); },
    onInstallOpencode: () => { void installOpencode(); },
    onUseOpencode: () => {
      ports.repopulateModels?.();
      state = {
        ...state,
        step: 'apiDone',
        doneKind: 'opencode',
        doneProviderName: 'OpenCode Free',
        doneModelCount: state.opencodeModelCount,
        status: null,
      };
      repaint();
    },
    onConnectLocal: (cand) => {
      void connectViaProbe(cand.endpoint, '', {
        doneKind: 'api',
        allowEmptyKey: true,
        connectingLocalId: cand.id,
      });
    },
    onPrefillLocalApi: (endpoint) => {
      state = { ...state, baseUrl: endpoint, apiKey: '' };
      selectStep('api');
    },
    onStartOAuth: startOAuth,
  };

  function maybeShow(opts?: { force?: boolean }): boolean {
    if (!opts?.force && isDismissed()) return false;
    if (doc.getElementById('onboardingModal')) return true;

    disposed = false;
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
  const apiRoot = getFeatureBinding('Api') as ({
    _ports?: EndpointPorts;
    [key: string]: unknown;
    providers?: { probe(url: string, key: string, mp: string): Promise<OnboardingProbeResponse | null> };
    modelRouting?: {
      get(): Promise<{ revision?: number } | null>;
      createProvider(
        bundle: Record<string, unknown>,
        revision: number,
      ): Promise<{ ok?: boolean; provider?: unknown; revision?: number; error?: string } | null>;
    };
    localServe?: {
      discover(signal?: AbortSignal): Promise<{ candidates?: OnboardingDiscoverCandidate[] } | null>;
    };
    oauth?: ReturnType<typeof createOauthEndpoints>;
  }) | undefined;
  if (apiRoot && apiRoot._ports) {
    attachLazyEndpoints(apiRoot as { _ports?: EndpointPorts; [key: string]: unknown }, 'oauth', createOauthEndpoints);
  }
  return {
    probeProvider: (baseUrl, apiKey) =>
      apiRoot?.providers ? apiRoot.providers.probe(baseUrl, apiKey, '') : Promise.resolve(null),
    getModelRouting: () =>
      apiRoot?.modelRouting ? apiRoot.modelRouting.get() : Promise.resolve(null),
    createProvider: (bundle, revision) =>
      apiRoot?.modelRouting ? apiRoot.modelRouting.createProvider(bundle, revision) : Promise.resolve(null),
    getAntigravityStatus: () =>
      apiRoot?.oauth ? apiRoot.oauth.antigravityStatus({}) : Promise.resolve(null),
    installAntigravity: () =>
      apiRoot?.oauth ? apiRoot.oauth.antigravityInstall({}) : Promise.resolve(null),
    loginAntigravity: () =>
      apiRoot?.oauth ? apiRoot.oauth.antigravityLogin({}) : Promise.resolve(null),
    verifyAntigravity: () =>
      apiRoot?.oauth ? apiRoot.oauth.antigravityVerify({}) : Promise.resolve(null),
    getOpencodeStatus: () =>
      apiRoot?.oauth ? apiRoot.oauth.opencodeStatus({}) : Promise.resolve(null),
    installOpencode: () =>
      apiRoot?.oauth ? apiRoot.oauth.opencodeInstall({}) : Promise.resolve(null),
    discoverLocalPools: () =>
      apiRoot?.localServe ? apiRoot.localServe.discover() : Promise.resolve(null),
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
