/**
 * Demand-loaded tool-round presentation bundle.
 * Keeps specialty tool presenters, icons, card registries, and timeline
 * builders out of the first-paint startup graph until a tool-bearing turn
 * renders. No browser globals or durable state.
 */
import {
  EXPLICIT_TOOL_ROUND_DISPLAY_NAMES,
  explicitToolRoundDisplay,
  isConversationMetadataToolRound,
  isMotionToolRound,
  isSearchToolRound,
  toolRoundDisplay,
} from './tool-round-presentation';
import {
  TOOL_ROUND_CHEVRON_RIGHT_SVG,
  toolRoundSvg,
} from './tool-round-icons';
import {
  computeExecutionBatches,
  isActiveToolStatus,
  presentToolExecutionPanel,
} from './tool-execution-groups';
import { isBatchExecutionGateway } from './execution-gateway';
import {
  isContextInjectionNote,
  contextNoteDisplayKind,
  sameContextNoteScope,
} from './context-note-grouping';
import {
  contextNoteFacet,
  contextNoteTextRuns,
} from './context-note-presentation';
import { renderMcpResourceLinks } from './mcp-resource-links';
import { createWriteGateRefusalPresentation } from './write-gate-refusal';
import { createToolHeaderPresentation } from './tool-header-presentation';
import { createToolResultPresentation } from './tool-result-presentation';
import { createToolSearchPresentation } from './tool-search-presentation';
import { createToolImagePresentation } from './tool-image-presentation';
import { createToolBrowserExecutionPresentation } from './tool-browser-execution-presentation';
import {
  createToolCommandExecutionPresentation,
  commandExecutionTiming,
} from './tool-command-execution-presentation';
import { createToolApprovalPresentation } from './tool-approval-presentation';
import { createToolInjectionPresentation } from './tool-injection-presentation';
import { createToolHumanGuidancePresentation } from './tool-human-guidance-presentation';
import { stripNoTranslateTags } from './shell-localization';
import { programExecutionCardHtml } from '../ui/program-execution-card';
import { createToolGroupPresentation } from '../ui/tool-groups/index';
import { handleToolExecutionDisclosureClick } from '../ui/tool-execution-disclosure';
import {
  projectChecklistHistory,
  isSupersededToolOrphan,
  renderToolSegmentTimeline,
} from '../ui/segment-timeline/index';
import {
  createLazyToolCardPresentation,
  handleToolCardClick,
} from '../ui/tool-cards/lazy';
import { createDemandScopedPresentationTicker } from '../application/demand-scoped-presentation-ticker';
import type { Translator } from '../../i18n';

export {
  EXPLICIT_TOOL_ROUND_DISPLAY_NAMES,
  TOOL_ROUND_CHEVRON_RIGHT_SVG,
  commandExecutionTiming,
  computeExecutionBatches,
  contextNoteDisplayKind,
  contextNoteFacet,
  contextNoteTextRuns,
  createDemandScopedPresentationTicker,
  createToolGroupPresentation,
  explicitToolRoundDisplay,
  handleToolCardClick,
  handleToolExecutionDisclosureClick,
  isActiveToolStatus,
  isBatchExecutionGateway,
  isContextInjectionNote,
  isConversationMetadataToolRound,
  isMotionToolRound,
  isSearchToolRound,
  isSupersededToolOrphan,
  presentToolExecutionPanel,
  programExecutionCardHtml,
  projectChecklistHistory,
  renderMcpResourceLinks,
  renderToolSegmentTimeline,
  sameContextNoteScope,
  stripNoTranslateTags,
  toolRoundDisplay,
  toolRoundSvg,
};

let paperProposalObserverPromise: Promise<void> | null = null;

function ensurePaperProposalObserver(translate: Translator): void {
  if (paperProposalObserverPromise) return;
  paperProposalObserverPromise = Promise.all([
    import('../../api/paper-documents'),
    import('../../features/paper/proposal-card'),
    import('../../features/paper/preview-rebuild'),
  ]).then(([{ paperDocumentsApi }, { installPaperProposalObserver }, { nudgePreviewRebuild }]) => {
    installPaperProposalObserver({
      api: paperDocumentsApi,
      tr: translate,
      onApplied: () => nudgePreviewRebuild(),
    });
  }).catch((error: unknown) => {
    paperProposalObserverPromise = null;
    console.warn('[PaperProposal] lazy observer failed:', error);
  });
}

export interface ToolRoundsPresentersPorts {
  translate: Translator;
  iconHtml: (name: string, size?: number | string) => string;
  renderMarkdown: (source: string) => string;
  resolveConversationTitle: (conversationId: string) => string;
  resolveMediaUrl: (url: string) => string;
  conversationTitle: (conversationId: string) => string;
  debugEnabled: () => boolean;
  assignmentConversation: (assignmentId: string) => Promise<string>;
  lookupConversationTitle: (conversationId: string) => Promise<string>;
  translationTarget: () => string;
  translateText: (source: string, target: string) => Promise<string>;
  loadLazyFeature: <T>(feature: string, load: () => Promise<T>) => Promise<T>;
}

export function createToolRoundsPresenters(ports: ToolRoundsPresentersPorts) {
  const writeGateRefusal = createWriteGateRefusalPresentation({
    translate: ports.translate,
    iconHtml: ports.iconHtml,
  });
  const header = createToolHeaderPresentation({
    translate: ports.translate,
    writeGateRefusal,
  });
  const result = createToolResultPresentation({
    renderMarkdown: ports.renderMarkdown,
    translate: ports.translate,
    writeGateRefusal,
  });
  const toolCardPresentation = createLazyToolCardPresentation({
    translate: ports.translate,
    markdown: ports.renderMarkdown,
    conversationTitle: ports.conversationTitle,
    debugEnabled: ports.debugEnabled,
    assignmentConversation: ports.assignmentConversation,
    lookupConversationTitle: ports.lookupConversationTitle,
    translationTarget: ports.translationTarget,
    translateText: ports.translateText,
  });
  const search = createToolSearchPresentation({
    translate: ports.translate,
    iconHtml: ports.iconHtml,
  });
  const image = createToolImagePresentation({
    translate: ports.translate,
    iconHtml: ports.iconHtml,
  });
  const browser = createToolBrowserExecutionPresentation({
    translate: ports.translate,
  });
  const command = createToolCommandExecutionPresentation({
    translate: ports.translate,
  });
  const approval = createToolApprovalPresentation({
    translate: ports.translate,
  });
  const injection = createToolInjectionPresentation({
    translate: ports.translate,
    renderMarkdown: ports.renderMarkdown,
    iconHtml: ports.iconHtml,
    resolveConversationTitle: ports.resolveConversationTitle,
    resolveMediaUrl: ports.resolveMediaUrl,
  });
  const guidance = createToolHumanGuidancePresentation({
    translate: ports.translate,
    renderMarkdown: ports.renderMarkdown,
  });

  const renderGenericToolResultHtml: typeof result.renderGenericResultHtml = (round, headerHtml, options) => {
    if ((round as { toolName?: string } | null | undefined)?.toolName === 'paper_propose_edits') {
      ensurePaperProposalObserver(ports.translate);
    }
    return result.renderGenericResultHtml(round, headerHtml, options);
  };

  const loadChecklistCardModule = () => ports.loadLazyFeature(
    'checklistCard', () => import('../ui/checklist-card'),
  );
  const loadTimerCardModule = () => ports.loadLazyFeature(
    'timerCard', () => Promise.all([
      import('../ui/timer-card'),
      import('../ui/timer-card/interactions'),
    ]).then(([card, interactions]) => ({ ...card, ...interactions })),
  );
  const loadProjectReceiptModule = () => ports.loadLazyFeature(
    'projectReceipt', () => import('../ui/project-receipt'),
  );
  const loadMotionCardModule = () => ports.loadLazyFeature(
    'motionCard', () => import('../ui/motion-card'),
  );

  return {
    toolResultPresentation: result,
    toolCardPresentation,
    toolHeaderQueryText: header.queryText,
    renderToolArtifactHeaderHtml: header.artifactHeaderHtml,
    renderRepoMapHeaderHtml: header.repoMapHeaderHtml,
    renderToolHeaderBadgeHtml: header.renderBadgeHtml,
    renderToolResultCompactionLabelHtml: result.renderCompactionLabelHtml,
    renderWriteToolResultHtml: result.renderWriteResultHtml,
    renderGenericToolResultHtml,
    renderToolSearchHtml: search.renderSearchHtml,
    renderToolImageHtml: image.renderImageHtml,
    renderToolBrowserExecutionHtml: browser.renderBrowserExecutionHtml,
    renderRunningToolCommandHtml: command.renderRunningCommandHtml,
    renderSettledToolCommandHtml: command.renderSettledCommandHtml,
    renderToolApprovalHtml: approval.renderApprovalHtml,
    renderToolInjectionHtml: injection.renderInjectionHtml,
    renderToolHumanGuidanceHtml: guidance.renderGuidanceHtml,
    loadChecklistCardModule,
    loadTimerCardModule,
    loadProjectReceiptModule,
    loadMotionCardModule,
  };
}
