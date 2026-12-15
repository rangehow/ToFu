/** Localized quick actions for the empty conversation, rendered by the lazy Studio surface. */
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
}

function cardIcon(icon: 'folder' | 'file' | 'book' | 'slides'): TemplateResult {
  if (icon === 'folder') {
    return html`
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M4 20h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.93a2 2 0 0 1-1.66-.9l-.82-1.2A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13c0 1.1.9 2 2 2Z"/>
        <path d="m9 14 2-2-2-2"/><path d="M13 15h3"/>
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
  if (icon === 'book') {
    return html`
      <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/>
        <path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z"/>
        <path d="M9 7h7"/><path d="M9 11h7"/><path d="M9 15h4"/>
      </svg>
    `;
  }
  return html`
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M2 3h20"/>
      <path d="M21 3v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V3"/>
      <path d="m7 21 5-5 5 5"/>
    </svg>
  `;
}

export function renderStudioLaunchpad(
  _state: StudioLaunchpadState,
  ports: StudioLaunchpadViewPorts,
): TemplateResult {
  return html`
    <div class="welcome-studio-grid" id="welcomeStudioLaunchpad" data-part="grid">
      ${STUDIO_LAUNCHPAD_CARDS.map(card => html`
        <button
          type="button"
          class="welcome-studio-card"
          data-part="card"
          data-studio-card=${card.id}
          @click=${() => ports.onLaunchCard(card.id)}
        >
          <span class="welcome-studio-card__icon" aria-hidden="true">${cardIcon(card.icon)}</span>
          <span class="welcome-studio-card__copy">
            <span class="welcome-studio-card__title">${ports.t(card.titleKey)}</span>
            <span class="welcome-studio-card__desc">${ports.t(card.descKey)}</span>
          </span>
        </button>
      `)}
    </div>
  `;
}
