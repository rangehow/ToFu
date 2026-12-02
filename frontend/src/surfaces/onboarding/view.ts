/**
 * Responsibility: pure declarative lit-html view for the first-run Onboarding
 * setup wizard (choose, api, oauth, apiDone steps).
 * Entry points: renderOnboardingModal, OnboardingState, OnboardingViewPorts.
 * Dependencies: ../runtime (lit-html).
 */
import { html, nothing, type TemplateResult } from '../runtime';

export type OnboardingStep = 'choose' | 'api' | 'oauth' | 'apiDone';

export interface OnboardingStatus {
  kind: 'loading' | 'success' | 'error';
  message: string;
}

export interface OnboardingState {
  step: OnboardingStep;
  baseUrl: string;
  apiKey: string;
  submitting: boolean;
  status: OnboardingStatus | null;
  doneProviderName: string;
  doneModelCount: number;
}

export interface OnboardingViewPorts {
  t(key: string, vars?: Record<string, string | number>): string;
  onClose(): void;
  onSelectStep(step: OnboardingStep): void;
  onBaseUrlInput(value: string): void;
  onApiKeyInput(value: string): void;
  onApiSubmit(): void;
  onStartOAuth(provider: 'claude' | 'codex'): void;
}

const STEP_INDEX: Record<OnboardingStep, number> = {
  choose: 1,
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
        <label for="obApiKey">${t('onboard.apiKeyLabel')} <span class="stg-required">*</span></label>
        <input
          type="password"
          id="obApiKey"
          placeholder="sk-..."
          autocomplete="off"
          .value=${state.apiKey}
          @input=${(e: Event) => ports.onApiKeyInput((e.target as HTMLInputElement).value)}
          @keydown=${(e: KeyboardEvent) => { if (e.key === 'Enter' && !state.submitting) ports.onApiSubmit(); }}
        />
      </div>
      <div
        id="obApiStatus"
        class=${state.status ? `stg-auto-status stg-auto-${state.status.kind}` : 'stg-auto-status'}
        style=${state.status ? 'display:block' : 'display:none'}
      >
        ${state.status?.message ?? ''}
      </div>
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
    body = html`
      <div class="ob-done">
        <div class="ob-done-icon">${iconCheck()}</div>
        <div class="ob-done-title">${t('onboard.doneTitle')}</div>
        <p class="stg-modal-desc">
          ${t('onboard.doneApiDesc', { name: state.doneProviderName, n: state.doneModelCount })}
        </p>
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
