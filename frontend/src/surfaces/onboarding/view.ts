/**
 * Responsibility: pure declarative lit-html view for the first-run Onboarding
 * setup wizard (choose, gemini, local, api, oauth, apiDone steps).
 * Entry points: renderOnboardingModal, OnboardingState, OnboardingViewPorts.
 * Dependencies: ../runtime (lit-html).
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type { AntigravityState, OpencodeState } from '../../api/endpoint-registry/oauth';

export type OnboardingStep = 'choose' | 'gemini' | 'local' | 'api' | 'oauth' | 'apiDone';

export interface OnboardingStatus {
  kind: 'loading' | 'success' | 'error';
  message: string;
}

export interface LocalPoolCandidate {
  id: string;
  name: string;
  endpoint: string;
  detail: string;
  connected?: boolean;
}

export interface OnboardingState {
  step: OnboardingStep;
  baseUrl: string;
  apiKey: string;
  geminiApiKey: string;
  submitting: boolean;
  status: OnboardingStatus | null;
  doneProviderName: string;
  doneModelCount: number;
  doneKind: 'api' | 'gemini' | 'opencode';
  geminiOauthLoading: boolean;
  geminiOauthState: AntigravityState | null;
  geminiOauthModelCount: number;
  geminiOauthBusy: 'install' | 'login' | null;
  localScanning: boolean;
  opencodeState: OpencodeState | null;
  opencodeModelCount: number;
  opencodeInstalling: boolean;
  localCandidates: LocalPoolCandidate[];
  connectingLocalId: string | null;
}

export interface OnboardingViewPorts {
  t(key: string, vars?: Record<string, string | number>): string;
  onClose(): void;
  onSelectStep(step: OnboardingStep): void;
  onBaseUrlInput(value: string): void;
  onApiKeyInput(value: string): void;
  onGeminiKeyInput(value: string): void;
  onApiSubmit(): void;
  onGeminiStudioSubmit(): void;
  onGeminiOAuthAction(): void;
  onGeminiOAuthDone(): void;
  onRescanLocal(): void;
  onInstallOpencode(): void;
  onUseOpencode(): void;
  onConnectLocal(candidate: LocalPoolCandidate): void;
  onPrefillLocalApi(endpoint: string): void;
  onStartOAuth(provider: 'claude' | 'codex' | 'gemini'): void;
}

const STEP_INDEX: Record<OnboardingStep, number> = {
  choose: 1,
  gemini: 2,
  local: 2,
  api: 2,
  oauth: 2,
  apiDone: 3,
};

function onCardKeydown(event: KeyboardEvent, activate: () => void): void {
  if (event.key === 'Enter' || event.key === ' ') {
    event.preventDefault();
    activate();
  }
}

const iconRocket = () => html`
  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M4.5 16.5c-1.5 1.26-2 5-2 5s3.74-.5 5-2c.71-.84.7-2.13-.09-2.91a2.18 2.18 0 0 0-2.91-.09z"/>
    <path d="m12 15-3-3a22 22 0 0 1 2-3.95A12.88 12.88 0 0 1 22 2c0 2.72-.78 7.5-6 11a22.35 22.35 0 0 1-4 2z"/>
    <path d="M9 12H4s.55-3.03 2-4c1.62-1.08 5 0 5 0"/>
    <path d="M12 15v5s3.03-.55 4-2c1.08-1.62 0-5 0-5"/>
  </svg>
`;

const iconSparkle = () => html`
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M12 3l2.2 6.8L21 12l-6.8 2.2L12 21l-2.2-6.8L3 12l6.8-2.2z"/>
  </svg>
`;

const iconCpu = () => html`
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <rect x="5" y="5" width="14" height="14" rx="2"/>
    <rect x="9" y="9" width="6" height="6"/>
    <path d="M9 2v3M15 2v3M9 19v3M15 19v3M2 9h3M2 15h3M19 9h3M19 15h3"/>
  </svg>
`;

const iconPlug = () => html`
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M12 22v-5"/><path d="M9 8V2"/><path d="M15 8V2"/>
    <path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z"/>
  </svg>
`;

const iconStar = () => html`
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>
  </svg>
`;

const iconBrain = () => html`
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M12 5a3 3 0 1 0-5.997.125 4 4 0 0 0-2.526 5.77 4 4 0 0 0 .556 6.588A4 4 0 1 0 12 18Z"/>
    <path d="M12 5a3 3 0 1 1 5.997.125 4 4 0 0 1 2.526 5.77 4 4 0 0 1-.556 6.588A4 4 0 1 1 12 18Z"/>
  </svg>
`;

const iconMessage = () => html`
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M7.9 20A9 9 0 1 0 4 16.1L2 22Z"/>
  </svg>
`;

const iconSearch = () => html`
  <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>
  </svg>
`;

const iconCheck = () => html`
  <svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M20 6 9 17l-5-5"/>
  </svg>
`;

function renderStatusBox(status: OnboardingStatus | null, id = 'obApiStatus'): TemplateResult {
  return html`
    <div
      id=${id}
      class=${status ? `stg-auto-status stg-auto-${status.kind}` : 'stg-auto-status'}
      style=${status ? 'display:block' : 'display:none'}
    >
      ${status?.message ?? ''}
    </div>
  `;
}

export function renderOnboardingModal(
  state: OnboardingState,
  ports: OnboardingViewPorts,
): TemplateResult {
  const { t } = ports;
  const stepNum = STEP_INDEX[state.step];

  let body: TemplateResult;
  let footer: TemplateResult;

  if (state.step === 'choose') {
    body = html`
      <p class="stg-modal-desc">${t('onboard.chooseTitle')}</p>
      <div class="ob-cards">
        <div
          class="ob-card ob-card--featured"
          id="obCardGemini"
          role="button"
          tabindex="0"
          @click=${() => ports.onSelectStep('gemini')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onSelectStep('gemini'))}
        >
          <div class="ob-card-head">
            <div class="ob-card-icon">${iconSparkle()}</div>
            <span class="ob-card-badge">${t('onboard.geminiCardBadge')}</span>
          </div>
          <div class="ob-card-title">${t('onboard.geminiCardTitle')}</div>
          <div class="ob-card-desc">${t('onboard.geminiCardDesc')}</div>
        </div>
        <div
          class="ob-card"
          id="obCardLocal"
          role="button"
          tabindex="0"
          @click=${() => ports.onSelectStep('local')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onSelectStep('local'))}
        >
          <div class="ob-card-icon">${iconCpu()}</div>
          <div class="ob-card-title">${t('onboard.localCardTitle')}</div>
          <div class="ob-card-desc">${t('onboard.localCardDesc')}</div>
        </div>
        <div
          class="ob-card"
          id="obCardApi"
          role="button"
          tabindex="0"
          @click=${() => ports.onSelectStep('api')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onSelectStep('api'))}
        >
          <div class="ob-card-icon">${iconPlug()}</div>
          <div class="ob-card-title">${t('onboard.apiCardTitle')}</div>
          <div class="ob-card-desc">${t('onboard.apiCardDesc')}</div>
        </div>
        <div
          class="ob-card"
          id="obCardOauth"
          role="button"
          tabindex="0"
          @click=${() => ports.onSelectStep('oauth')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onSelectStep('oauth'))}
        >
          <div class="ob-card-icon">${iconStar()}</div>
          <div class="ob-card-title">${t('onboard.oauthCardTitle')}</div>
          <div class="ob-card-desc">${t('onboard.oauthCardDesc')}</div>
        </div>
      </div>
    `;
    footer = html`
      <button type="button" class="stg-btn-secondary" id="obSkip" @click=${() => ports.onClose()}>
        ${t('onboard.skip')}
      </button>
    `;
  } else if (state.step === 'gemini') {
    const oauthState = state.geminiOauthState;
    let oauthStatusText = t('onboard.geminiOauthChecking');
    if (!state.geminiOauthLoading) {
      if (oauthState === 'ready') {
        oauthStatusText = t('onboard.geminiOauthReady', { n: state.geminiOauthModelCount });
      } else if (oauthState === 'missing_cli') {
        oauthStatusText = t('onboard.geminiOauthMissing');
      } else if (oauthState === 'login_required') {
        oauthStatusText = t('onboard.geminiOauthNeedLogin');
      } else {
        oauthStatusText = t('onboard.geminiOauthUnsupported');
      }
    }
    const oauthBtnLabel = state.geminiOauthBusy === 'install'
      ? t('onboard.geminiOauthInstalling')
      : state.geminiOauthBusy === 'login'
        ? t('onboard.geminiOauthLoggingIn')
        : oauthState === 'missing_cli'
          ? t('onboard.geminiOauthInstallBtn')
          : t('onboard.geminiOauthLoginBtn');
    const canOauthAction = !state.geminiOauthLoading
      && (oauthState === 'missing_cli' || oauthState === 'login_required');

    body = html`
      <p class="stg-modal-desc">${t('onboard.geminiTitle')}</p>
      <div class="ob-section-box" id="obGeminiOauthBox">
        <div class="ob-section-head">
          <span class="ob-section-title">${t('onboard.geminiOauthTitle')}</span>
          ${oauthState === 'ready'
            ? html`<span class="ob-tag-ok">${t('onboard.localConnectedBadge')}</span>`
            : nothing}
        </div>
        <p class="ob-probe-detail">${oauthStatusText}</p>
        <div class="ob-quick-chips">
          ${oauthState === 'ready'
            ? html`
                <button
                  type="button"
                  class="stg-btn-primary"
                  id="obGeminiOauthUse"
                  @click=${() => ports.onGeminiOAuthDone()}
                >
                  ${t('onboard.doneStart')}
                </button>
              `
            : canOauthAction
              ? html`
                  <button
                    type="button"
                    class="stg-btn-primary"
                    id="obGeminiOauthGo"
                    ?disabled=${state.geminiOauthBusy !== null}
                    @click=${() => ports.onGeminiOAuthAction()}
                  >
                    ${oauthBtnLabel}
                  </button>
                `
              : nothing}
        </div>
      </div>

      <div class="ob-section-box" id="obGeminiStudioBox">
        <div class="ob-section-head">
          <span class="ob-section-title">${t('onboard.geminiStudioTitle')}</span>
          <a
            class="ob-section-link"
            href="https://aistudio.google.com/apikey"
            target="_blank"
            rel="noopener noreferrer"
          >
            ${t('onboard.geminiStudioGetKey')}
          </a>
        </div>
        <div class="ob-inline-row">
          <input
            type="password"
            id="obGeminiKey"
            placeholder="AIza..."
            autocomplete="off"
            .value=${state.geminiApiKey}
            @input=${(e: Event) => ports.onGeminiKeyInput((e.target as HTMLInputElement).value)}
            @keydown=${(e: KeyboardEvent) => { if (e.key === 'Enter' && !state.submitting) ports.onGeminiStudioSubmit(); }}
          />
          <button
            type="button"
            class="stg-btn-primary"
            id="obGeminiStudioGo"
            ?disabled=${state.submitting}
            @click=${() => ports.onGeminiStudioSubmit()}
          >
            ${state.submitting ? t('onboard.apiProbing') : t('onboard.geminiStudioConnect')}
          </button>
        </div>
      </div>
      ${renderStatusBox(state.status, 'obGeminiStatus')}
    `;
    footer = html`
      <button type="button" class="stg-btn-secondary" id="obBack" @click=${() => ports.onSelectStep('choose')}>
        ${t('onboard.back')}
      </button>
    `;
  } else if (state.step === 'local') {
    body = html`
      <p class="stg-modal-desc">${t('onboard.localTitle')}</p>
      ${state.localScanning
        ? html`<div class="stg-auto-status stg-auto-loading" id="obLocalScanning">${t('onboard.localScanning')}</div>`
        : nothing}

      <div class="ob-probe-list" id="obLocalPoolList">
        <div class="ob-probe-row" id="obOpencodeRow">
          <div class="ob-probe-info">
            <div class="ob-probe-name">${t('onboard.localOpencodeTitle')}</div>
            <div class="ob-probe-detail">
              ${state.opencodeState === 'ready'
                ? t('onboard.localOpencodeReady', { n: state.opencodeModelCount })
                : t('onboard.localOpencodeMissing')}
            </div>
          </div>
          <div>
            ${state.opencodeState === 'ready'
              ? html`
                  <button
                    type="button"
                    class="stg-btn-primary"
                    id="obOpencodeUse"
                    @click=${() => ports.onUseOpencode()}
                  >
                    ${t('onboard.localOpencodeUse')}
                  </button>
                `
              : state.opencodeState === 'missing_cli' || state.opencodeState === 'login_required'
                ? html`
                    <button
                      type="button"
                      class="stg-btn-primary"
                      id="obOpencodeInstall"
                      ?disabled=${state.opencodeInstalling}
                      @click=${() => ports.onInstallOpencode()}
                    >
                      ${state.opencodeInstalling
                        ? t('onboard.localOpencodeInstalling')
                        : t('onboard.localOpencodeInstall')}
                    </button>
                  `
                : nothing}
          </div>
        </div>

        ${state.localCandidates.map((cand) => html`
          <div class="ob-probe-row" data-local-candidate=${cand.id}>
            <div class="ob-probe-info">
              <div class="ob-probe-name">${cand.name}</div>
              <div class="ob-probe-detail">${cand.detail}</div>
              <code class="ob-probe-code">${cand.endpoint}</code>
            </div>
            <div>
              ${cand.connected
                ? html`<span class="ob-tag-ok">${t('onboard.localConnectedBadge')}</span>`
                : html`
                    <button
                      type="button"
                      class="stg-btn-primary"
                      data-connect-local=${cand.id}
                      ?disabled=${state.connectingLocalId !== null || state.submitting}
                      @click=${() => ports.onConnectLocal(cand)}
                    >
                      ${state.connectingLocalId === cand.id
                        ? t('onboard.apiProbing')
                        : t('onboard.localConnectBtn')}
                    </button>
                  `}
            </div>
          </div>
        `)}
      </div>

      ${!state.localScanning && state.localCandidates.length === 0
        ? html`
            <div class="ob-section-box">
              <p class="ob-probe-detail">${t('onboard.localNoneFound')}</p>
              <div class="ob-quick-chips">
                <button
                  type="button"
                  class="ob-chip-btn"
                  id="obQuickOllama"
                  @click=${() => ports.onPrefillLocalApi('http://127.0.0.1:11434/v1')}
                >
                  Ollama · 127.0.0.1:11434/v1
                </button>
                <button
                  type="button"
                  class="ob-chip-btn"
                  id="obQuickLmStudio"
                  @click=${() => ports.onPrefillLocalApi('http://127.0.0.1:1234/v1')}
                >
                  LM Studio · 127.0.0.1:1234/v1
                </button>
              </div>
            </div>
          `
        : nothing}

      ${renderStatusBox(state.status, 'obLocalStatus')}
    `;
    footer = html`
      <button type="button" class="stg-btn-secondary" id="obBack" @click=${() => ports.onSelectStep('choose')}>
        ${t('onboard.back')}
      </button>
      <button
        type="button"
        class="stg-btn-secondary"
        id="obLocalRescan"
        ?disabled=${state.localScanning}
        @click=${() => ports.onRescanLocal()}
      >
        ${t('onboard.localRescan')}
      </button>
    `;
  } else if (state.step === 'api') {
    body = html`
      <p class="stg-modal-desc">${t('onboard.apiTitle')}</p>
      <div class="stg-field">
        <label for="obApiUrl">${t('onboard.apiUrlLabel')} <span class="stg-required">*</span></label>
        <input
          type="text"
          id="obApiUrl"
          placeholder="https://api.deepseek.com"
          autocomplete="url"
          .value=${state.baseUrl}
          @input=${(e: Event) => ports.onBaseUrlInput((e.target as HTMLInputElement).value)}
        />
        <span class="stg-hint">${t('onboard.apiUrlHint')}</span>
      </div>
      <div class="stg-field">
        <label for="obApiKey">${t('onboard.apiKeyLabel')}</label>
        <input
          type="password"
          id="obApiKey"
          placeholder="sk-..."
          autocomplete="off"
          .value=${state.apiKey}
          @input=${(e: Event) => ports.onApiKeyInput((e.target as HTMLInputElement).value)}
          @keydown=${(e: KeyboardEvent) => { if (e.key === 'Enter' && !state.submitting) ports.onApiSubmit(); }}
        />
        <span class="stg-hint">${t('onboard.apiKeyOptionalLocal')}</span>
      </div>
      ${renderStatusBox(state.status, 'obApiStatus')}
    `;
    footer = html`
      <button type="button" class="stg-btn-secondary" id="obBack" @click=${() => ports.onSelectStep('choose')}>
        ${t('onboard.back')}
      </button>
      <button
        type="button"
        class="stg-btn-primary"
        id="obApiGo"
        ?disabled=${state.submitting}
        @click=${() => ports.onApiSubmit()}
      >
        ${state.submitting ? t('onboard.apiProbing') : html`${iconSearch()} ${t('onboard.apiProbe')}`}
      </button>
    `;
  } else if (state.step === 'oauth') {
    body = html`
      <p class="stg-modal-desc">${t('onboard.oauthTitle')}</p>
      <div class="ob-cards">
        <div
          class="ob-card ob-card--featured"
          id="obCardGeminiOauth"
          role="button"
          tabindex="0"
          @click=${() => ports.onStartOAuth('gemini')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onStartOAuth('gemini'))}
        >
          <div class="ob-card-icon">${iconSparkle()}</div>
          <div class="ob-card-title">Google Gemini</div>
          <div class="ob-card-desc">${t('onboard.oauthGeminiDesc')}</div>
        </div>
        <div
          class="ob-card"
          id="obCardClaude"
          role="button"
          tabindex="0"
          @click=${() => ports.onStartOAuth('claude')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onStartOAuth('claude'))}
        >
          <div class="ob-card-icon">${iconBrain()}</div>
          <div class="ob-card-title">Claude Pro / Max</div>
          <div class="ob-card-desc">${t('onboard.oauthClaudeDesc')}</div>
        </div>
        <div
          class="ob-card"
          id="obCardCodex"
          role="button"
          tabindex="0"
          @click=${() => ports.onStartOAuth('codex')}
          @keydown=${(e: KeyboardEvent) => onCardKeydown(e, () => ports.onStartOAuth('codex'))}
        >
          <div class="ob-card-icon">${iconMessage()}</div>
          <div class="ob-card-title">ChatGPT Plus / Pro</div>
          <div class="ob-card-desc">${t('onboard.oauthCodexDesc')}</div>
        </div>
      </div>
      <p class="ob-note">${t('onboard.oauthNote')}</p>
    `;
    footer = html`
      <button type="button" class="stg-btn-secondary" id="obBack" @click=${() => ports.onSelectStep('choose')}>
        ${t('onboard.back')}
      </button>
    `;
  } else {
    const doneDesc = state.doneKind === 'gemini'
      ? t('onboard.geminiOauthDoneDesc', { n: state.doneModelCount })
      : t('onboard.doneApiDesc', { name: state.doneProviderName, n: state.doneModelCount });
    body = html`
      <div class="ob-done">
        <div class="ob-done-icon">${iconCheck()}</div>
        <div class="ob-done-title">${t('onboard.doneTitle')}</div>
        <p class="stg-modal-desc">${doneDesc}</p>
      </div>
    `;
    footer = html`
      <button type="button" class="stg-btn-primary" id="obStart" @click=${() => ports.onClose()}>
        ${t('onboard.doneStart')}
      </button>
    `;
  }

  return html`
    <div class="stg-modal ob-modal" data-part="dialog">
      <div class="stg-modal-header" data-part="header">
        <span class="stg-modal-title">${iconRocket()} ${t('onboard.title')}</span>
        <button type="button" class="stg-modal-close" id="obCloseX" aria-label="Close" @click=${() => ports.onClose()}>
          ✕
        </button>
      </div>
      <div class="stg-modal-body" data-part="body">
        ${state.step !== 'choose'
          ? html`<span class="ob-step-line">${t('onboard.stepOf', { a: stepNum, b: 3 })}</span>`
          : nothing}
        ${body}
      </div>
      <div class="stg-modal-footer" data-part="footer">${footer}</div>
    </div>
  `;
}
