/**
 * Studio Launchpad for the classic Welcome screen (`#welcome`).
 *
 * Responsibility: surface ToFu Studio's four flagship product capabilities
 * (AI Virtual Office, Paper & Research Studio, Verified Deliverables, and
 * Multi-Subscription / Multi-Device unification) as zero-friction first-minute
 * launch cards without duplicating any downstream feature owner.
 *
 * Entry points: `STUDIO_LAUNCHPAD_CARDS`, `renderStudioLaunchpadHtml`, `launchStudioCard`.
 * Dependencies: `icons.ts`, `html-safety.ts`, `i18n`, `application-shell/page-host.ts`.
 */

import { escapeHtml } from '../html-safety';
import { t, type Translator } from '../i18n';
import { iconHtml } from '../icons';
import { goToWorkspace } from './page-host';

export type StudioCardId = 'office' | 'paper' | 'deliverables' | 'subscriptions';

export const STUDIO_LAUNCHPAD_CARDS = Object.freeze([
  {
    id: 'office' as const,
    code: '01 · OFFICE',
    icon: 'users' as const,
    titleKey: 'welcome.studio.officeTitle' as const,
    descKey: 'welcome.studio.officeDesc' as const,
  },
  {
    id: 'paper' as const,
    code: '02 · RESEARCH',
    icon: 'file' as const,
    titleKey: 'welcome.studio.paperTitle' as const,
    descKey: 'welcome.studio.paperDesc' as const,
  },
  {
    id: 'deliverables' as const,
    code: '03 · DELIVER',
    icon: 'slides' as const,
    titleKey: 'welcome.studio.deliverableTitle' as const,
    descKey: 'welcome.studio.deliverableDesc' as const,
  },
  {
    id: 'subscriptions' as const,
    code: '04 · FABRIC',
    icon: 'layers' as const,
    titleKey: 'welcome.studio.subsTitle' as const,
    descKey: 'welcome.studio.subsDesc' as const,
  },
]);

export type StudioLaunchpadCard = (typeof STUDIO_LAUNCHPAD_CARDS)[number];

export interface StudioLaunchpadDeps {
  goToWorkspace?: (path: string) => void;
  jumpToSetting?: (key: string) => void;
  getComposer?: () => HTMLTextAreaElement | null;
  translate?: Translator;
}

export function renderStudioLaunchpadHtml(translate: Translator = t): string {
  const cards = STUDIO_LAUNCHPAD_CARDS.map((card) => {
    const title = escapeHtml(translate(card.titleKey));
    const desc = escapeHtml(translate(card.descKey));
    return (
      '<button type="button" class="welcome-studio-card" data-studio-card="' + card.id + '" ' +
      'data-tofu-action="launchStudioCard(\'' + card.id + '\')">' +
        '<span class="welcome-studio-card__icon" aria-hidden="true">' + iconHtml(card.icon, 16) + '</span>' +
        '<span class="welcome-studio-card__body">' +
          '<span class="welcome-studio-card__eyebrow">' + card.code + '</span>' +
          '<strong class="welcome-studio-card__title" data-i18n="' + card.titleKey + '">' + title + '</strong>' +
          '<span class="welcome-studio-card__desc" data-i18n="' + card.descKey + '">' + desc + '</span>' +
        '</span>' +
        '<span class="welcome-studio-card__arrow" aria-hidden="true">' + iconHtml('arrowRight', 14) + '</span>' +
      '</button>'
    );
  }).join('');
  const barNote = escapeHtml(translate('welcome.studio.editionBarNote'));
  const barAction = escapeHtml(translate('welcome.studio.editionBarAction'));
  return (
    '<div class="welcome-studio-wrap">' +
      '<div class="welcome-studio-grid" id="welcomeStudioLaunchpad" role="group">' + cards + '</div>' +
      '<div class="welcome-studio-edition-bar">' +
        '<span data-i18n="welcome.studio.editionBarNote">' + barNote + '</span>' +
        '<button type="button" class="welcome-studio-edition-link" data-i18n="welcome.studio.editionBarAction" data-tofu-action="jumpToSetting(\'edition\')">' + barAction + '</button>' +
      '</div>' +
    '</div>'
  );
}

export function launchStudioCard(cardId: unknown, deps: StudioLaunchpadDeps = {}): boolean {
  if (typeof cardId !== 'string') return false;
  const nav = deps.goToWorkspace ?? goToWorkspace;
  const translate = deps.translate ?? t;
  const openSetting = deps.jumpToSetting ?? ((key: string) => {
    const action = window.TofuModules?.resolveAction?.('jumpToSetting');
    if (typeof action === 'function') action(key);
  });

  switch (cardId) {
    case 'office':
      nav('world');
      return true;
    case 'paper':
      nav('paper');
      return true;
    case 'subscriptions':
      openSetting('oauth');
      return true;
    case 'deliverables': {
      const input = deps.getComposer
        ? deps.getComposer()
        : document.getElementById('userInput') as HTMLTextAreaElement | null;
      if (!input) return false;
      const prompt = translate('welcome.studio.deliverablePrompt');
      input.value = prompt;
      input.dispatchEvent(new Event('input', { bubbles: true }));
      input.focus();
      if (typeof input.setSelectionRange === 'function') {
        input.setSelectionRange(prompt.length, prompt.length);
      }
      return true;
    }
    default:
      return false;
  }
}
