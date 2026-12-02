/**
 * Responsibility: pure declarative lit-html view for the Welcome Screen Studio
 * Launchpad (4 flagship quick-start cards + Studio Edition status bar).
 * Entry points: renderStudioLaunchpad, StudioLaunchpadState, StudioLaunchpadViewPorts.
 * Dependencies: ../runtime (lit-html), ../../application-shell/studio-launchpad.
 */
import { html, type TemplateResult } from '../runtime';
import {
  STUDIO_LAUNCHPAD_CARDS,
  type StudioCardId,
} from '../../application-shell/studio-launchpad';

export interface StudioLaunchpadState {
  language: string;
}

export interface StudioLaunchpadViewPorts {
  t(key: string): string;
  onLaunchCard(cardId: StudioCardId): void;
  onOpenEdition(): void;
}

function cardIcon(icon: 'users' | 'file' | 'slides' | 'layers'): TemplateResult {
  if (icon === 'users') {
    return html`
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/>
        <circle cx="9" cy="7" r="4"/>
        <path d="M22 21v-2a4 4 0 0 0-3-3.87"/>
        <path d="M16 3.13a4 4 0 0 1 0 7.75"/>
      </svg>
    `;
  }
  if (icon === 'file') {
    return html`
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/>
        <path d="M14 2v4a2 2 0 0 0 2 2h4"/>
        <path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/>
      </svg>
    `;
  }
  if (icon === 'slides') {
    return html`
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M2 3h20"/>
        <path d="M21 3v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V3"/>
        <path d="m7 21 5-5 5 5"/>
      </svg>
    `;
  }
  return html`
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="m12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83Z"/>
      <path d="m22 17.65-9.17 4.16a2 2 0 0 1-1.66 0L2 17.65"/>
      <path d="m22 12.65-9.17 4.16a2 2 0 0 1-1.66 0L2 12.65"/>
    </svg>
  `;
}

const iconArrowRight = () => html`
  <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M5 12h14"/><path d="m12 5 7 7-7 7"/>
  </svg>
`;

export function renderStudioLaunchpad(
  _state: StudioLaunchpadState,
  ports: StudioLaunchpadViewPorts,
): TemplateResult {
  const { t } = ports;
  return html`
    <div class="welcome-studio-wrap" data-part="wrap">
      <div class="welcome-studio-grid" id="welcomeStudioLaunchpad" role="group" data-part="grid">
        ${STUDIO_LAUNCHPAD_CARDS.map(card => html`
          <button
            type="button"
            class="welcome-studio-card"
            data-part="card"
            data-studio-card=${card.id}
            @click=${() => ports.onLaunchCard(card.id)}
          >
            <span class="welcome-studio-card__icon" aria-hidden="true">${cardIcon(card.icon)}</span>
            <span class="welcome-studio-card__body">
              <span class="welcome-studio-card__eyebrow">${card.code}</span>
              <strong class="welcome-studio-card__title" data-i18n=${card.titleKey}>${t(card.titleKey)}</strong>
              <span class="welcome-studio-card__desc" data-i18n=${card.descKey}>${t(card.descKey)}</span>
            </span>
            <span class="welcome-studio-card__arrow" aria-hidden="true">${iconArrowRight()}</span>
          </button>
        `)}
      </div>
      <div class="welcome-studio-edition-bar" data-part="edition-bar">
        <span data-i18n="welcome.studio.editionBarNote">${t('welcome.studio.editionBarNote')}</span>
        <button
          type="button"
          class="welcome-studio-edition-link"
          data-i18n="welcome.studio.editionBarAction"
          @click=${() => ports.onOpenEdition()}
        >
          ${t('welcome.studio.editionBarAction')}
        </button>
      </div>
    </div>
  `;
}
