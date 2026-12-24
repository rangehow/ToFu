/** Welcome shortcuts and their dispatch to the existing workspace and composer owners.
 * Focuses on 4 distinct high-frequency starting intents without duplicating the topbar. */
import { attachPendingComposerIntent } from '../conversation/application/turn-intent';
import { t, type Translator } from '../i18n';
import { goToWorkspace } from './page-host';

export type StudioCardId = 'project' | 'paper' | 'knowledge' | 'deliverables';

export const STUDIO_LAUNCHPAD_CARDS = Object.freeze([
  {
    id: 'project' as const,
    icon: 'folder' as const,
    titleKey: 'welcome.intent.projectTitle' as const,
    descKey: 'welcome.intent.projectDesc' as const,
  },
  {
    id: 'paper' as const,
    icon: 'file' as const,
    titleKey: 'welcome.intent.paperTitle' as const,
    descKey: 'welcome.intent.paperDesc' as const,
  },
  {
    id: 'knowledge' as const,
    icon: 'book' as const,
    titleKey: 'welcome.intent.knowledgeTitle' as const,
    descKey: 'welcome.intent.knowledgeDesc' as const,
  },
  {
    id: 'deliverables' as const,
    icon: 'slides' as const,
    titleKey: 'welcome.studio.deliverableTitle' as const,
    descKey: 'welcome.intent.createDesc' as const,
  },
]);

export type StudioLaunchpadCard = (typeof STUDIO_LAUNCHPAD_CARDS)[number];

export interface StudioLaunchpadDeps {
  goToWorkspace?: (path: string) => void;
  openProjectModal?: () => void;
  getComposer?: () => HTMLTextAreaElement | null;
  translate?: Translator;
}

export function launchStudioCard(cardId: unknown, deps: StudioLaunchpadDeps = {}): boolean {
  if (typeof cardId !== 'string') return false;
  const nav = deps.goToWorkspace ?? goToWorkspace;
  const translate = deps.translate ?? t;
  const openProject = deps.openProjectModal ?? (() => {
    const action = window.TofuModules?.resolveAction?.('openProjectModal');
    if (typeof action === 'function') action();
  });

  switch (cardId) {
    case 'project':
      openProject();
      return true;
    case 'paper':
      nav('paper');
      return true;
    case 'knowledge':
      nav('knowledge');
      return true;
    case 'deliverables': {
      const input = deps.getComposer
        ? deps.getComposer()
        : document.getElementById('userInput') as HTMLTextAreaElement | null;
      if (!input) return false;
      const doc = input.ownerDocument ?? document;
      attachPendingComposerIntent(
        {
          intent: 'deliverables.start',
          displayLabel: translate('welcome.studio.deliverableTitle'),
        },
        {
          doc,
          focusComposer: false,
          placeholder: translate('welcome.studio.deliverablePrompt'),
        },
      );
      input.focus();
      return true;
    }
    default:
      return false;
  }
}
