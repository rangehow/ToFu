/** Welcome shortcuts and their dispatch to the existing workspace and composer owners. */
import { t, type Translator } from '../i18n';
import { goToWorkspace } from './page-host';

export type StudioCardId = 'office' | 'paper' | 'deliverables' | 'subscriptions';

export const STUDIO_LAUNCHPAD_CARDS = Object.freeze([
  {
    id: 'office' as const,
    icon: 'users' as const,
    titleKey: 'world.switch.office' as const,
  },
  {
    id: 'paper' as const,
    icon: 'file' as const,
    titleKey: 'topbar.paper' as const,
  },
  {
    id: 'deliverables' as const,
    icon: 'slides' as const,
    titleKey: 'welcome.studio.deliverableTitle' as const,
  },
  {
    id: 'subscriptions' as const,
    icon: 'layers' as const,
    titleKey: 'settings.tabOAuth' as const,
  },
]);

export type StudioLaunchpadCard = (typeof STUDIO_LAUNCHPAD_CARDS)[number];

export interface StudioLaunchpadDeps {
  goToWorkspace?: (path: string) => void;
  jumpToSetting?: (key: string) => void;
  getComposer?: () => HTMLTextAreaElement | null;
  translate?: Translator;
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
      if (!input.value.trim()) {
        input.value = translate('welcome.studio.deliverablePrompt');
        input.dispatchEvent(new Event('input', { bubbles: true }));
      }
      input.focus();
      return true;
    }
    default:
      return false;
  }
}
