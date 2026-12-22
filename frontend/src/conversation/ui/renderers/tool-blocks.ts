/**
 * Tool, program and injection projections. Delegates rich markup to injected
 * ports and lazy full results to the existing lifecycle owner.
 * Entry points: renderToolBlock, renderProgramBlock, renderInjectionBlock, disposeToolBlock.
 * Dependencies: conversation-view-model, program-execution-card,
 * tool-fallback-presentation,
 * lazy-tool-result, ports, stable-dom, localized-copy.
 */
import {
  disposeRichResponseIfLoaded,
  guidancePromptBlock,
  isGuidanceAnswerMode,
  mayHaveRichToolResult,
} from '../../../rich-response/detect';
import {
  type ConversationBlockViewModel,
  type ConversationTurnViewModel,
} from '../../presentation/conversation-view-model';
import { mountToolResourceOfferFields } from '../tool-cards/core';
import { programExecutionCardHtml } from '../program-execution-card';

import { effectiveGatewayToolArgs } from '../../presentation/execution-gateway';
import { isNativeProgramGateway } from '../../presentation/program-gateway-presentation';

import { isActiveToolStatus, programChildParentCallId } from '../../presentation/tool-execution-groups';
import { buildToolFallbackCard } from '../../presentation/tool-fallback-presentation';
import {
  bindLazyToolResult,
  loadedToolResult,

  loadedToolResultResults,
  disposeLazyToolResult,
} from '../lazy-tool-result';
import type { ClassicConversationRendererPorts } from './ports';

import type { ChoicePorts } from '../../../rich-response/choices';
import {
  setManagedRichHtml,
  resetManagedHtml,
  preserveDetailsOpen,
} from './stable-dom';
import { displayJson, textFor } from './localized-copy';
import { mountToolDiffReview } from '../tool-diff-review';
import { decorateToolSummary } from '../tool-summary';
import { disposeToolEffectNotice, renderToolEffectNotice } from './tool-effect-notice';
import { toolEffectNotice } from '../../presentation/tool-effect-presentation';


interface RichToolModules {
  renderer: typeof import('../../../rich-response/renderer');
  toolResult: typeof import('../../../rich-response/tool-result');
}
let loadedRichTool: RichToolModules | null = null;
let loadingRichTool: Promise<RichToolModules> | null = null;

function loadRichToolModules(): Promise<RichToolModules> {
  if (loadedRichTool) return Promise.resolve(loadedRichTool);
  if (!loadingRichTool) {
    const pending = Promise.all([
      import('../../../rich-response/renderer'),
      import('../../../rich-response/tool-result'),
    ]).then(([renderer, toolResult]) => {
      loadedRichTool = { renderer, toolResult };
      return loadedRichTool;
    }).catch((error: unknown) => {
      if (loadingRichTool === pending) loadingRichTool = null;
      throw error;
    });
    loadingRichTool = pending;
  }
  return loadingRichTool;
}

interface PendingChoiceLoad {
  guidanceId: string;
  controller: AbortController;
  prefetched: ReturnType<ChoicePorts['load']>;
  token: number;
  run: (mod: RichToolModules) => void;
}

interface ToolBodyState {
  materialized: boolean; detach?: () => void; rich?: HTMLElement; choices?: ChoicePorts; choiceScope?: string;
  pendingChoice?: PendingChoiceLoad;
  pendingRichToken?: number;
  disposed?: boolean;
  /** Unsubscribes this block from tool-card facts that settle after paint (titles, translations). */
  unsubscribeCard?: () => void;
}
const toolBodies = new WeakMap<HTMLElement, ToolBodyState>();

/** Retire the whole occurrence only on removal or replacement by a different family. */
export function disposeToolBlock(node: HTMLElement): void {
  disposeToolEffectNotice(node);
  disposeLazyToolResult(node);
  disposeToolBody(node);
}

/** A compatible program repaint can replace its body while retaining loaded evidence. */
export function disposeToolBody(node: HTMLElement): void {
  const state = toolBodies.get(node);
  if (state) {
    state.disposed = true;
    state.pendingRichToken = (state.pendingRichToken ?? 0) + 1;
    if (state.pendingChoice) {
      state.pendingChoice.controller.abort();
      state.pendingChoice = undefined;
    }
    if (state.rich) disposeRichResponseIfLoaded(state.rich);
    state.detach?.();
    state.unsubscribeCard?.();
  }
  toolBodies.delete(node);
}

function renderToolBlockContent(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'tool' }>,
  turn: ConversationTurnViewModel,
  ports: ClassicConversationRendererPorts,
): void {
  node.className = 'conversation-block conversation-block--tool';

  const gatewayArgs = effectiveGatewayToolArgs(block.input, block.round?.toolArgs);
  if (isNativeProgramGateway({ ...block.round, toolName: block.name, toolArgs: gatewayArgs })) {
    const reference = block.round?._snapshotToolResult;
    const loaded = loadedToolResult(node, reference);
    // A live turn announces the call (and streams its code) before a round
    // exists. A settled Turn's unanswered call is history, never in flight.
    const live = turn.status === 'pending' || turn.status === 'running';
    const status = block.round?.status ?? block.result?.status;
    const round = { ...block.round, toolName: block.name, toolArgs: gatewayArgs,
      status: live ? status ?? 'pending' : isActiveToolStatus(status) ? undefined : status,
      result: block.result };
    if (loaded !== undefined) { delete round._snapshotToolResult; round.toolContent = loaded; }
    node.classList.remove('ptool-parent-child'); delete node.dataset.parentToolCallId;
    disposeToolBody(node);
    setManagedRichHtml(node, programExecutionCardHtml(round,
      (key, fallback, values) => textFor(ports, key, fallback, values)));
    bindLazyToolResult(node, reference, () => renderToolBlock(node, block, turn, ports), {
      loading: () => textFor(ports, 'common.loading', 'Loading…'),
      retry: () => textFor(ports, 'tool.resultRetry', 'Retry'),
      failure: stale => textFor(ports, stale ? 'tool.resultStale' : 'tool.resultLoadFailed',
        stale ? 'This message changed. Reopen the conversation.' : 'Could not load output. Please retry.'),
    }, ports.loadToolResult);
    return;
  }

  const rawParentId = programChildParentCallId(block.round);
  // Only indent a child call when its parent is an actual visible program card
  // (or when invoked standalone in unit harnesses without `turn.blocks`).
  // Hidden batch gateways (`execute({ calls: [...] })`) render no parent card,
  // so their children sit flush with every sibling call.
  const hasTurnBlocks = Array.isArray(turn?.blocks) && turn.blocks.length > 0;
  const parentId = rawParentId && (!hasTurnBlocks || turn.blocks.some(
    (candidate) => candidate.kind === 'program'
      && (candidate.programCallId === rawParentId || candidate.round?._programCallId === rawParentId),
  )) ? rawParentId : '';
  node.classList.toggle('ptool-parent-child', Boolean(parentId));
  if (parentId) node.dataset.parentToolCallId = parentId;
  else delete node.dataset.parentToolCallId;
  const reference = block.round?._snapshotToolResult;
  const loaded = loadedToolResult(node, reference);
  const bodyState = toolBodies.get(node) ?? { materialized: false };
  toolBodies.set(node, bodyState);
  bodyState.unsubscribeCard?.();
  bodyState.unsubscribeCard = undefined;

  const choiceConversationId = turn.source?.conversationId;
  const choiceScope = JSON.stringify([choiceConversationId, turn.turnId]);
  if (bodyState.choiceScope !== choiceScope) {
    bodyState.choices = choiceConversationId && turn.turnId ? ports.choiceInteractions?.(choiceConversationId, turn.turnId) : undefined;
    bodyState.choiceScope = choiceScope;
    if (bodyState.pendingChoice) {
      bodyState.pendingChoice.controller.abort();
      bodyState.pendingChoice = undefined;
    }
    if (bodyState.rich) disposeRichResponseIfLoaded(bodyState.rich);
  }
  // "Answer in conversation" scrolls to and highlights this question by its id (conversation-viewport.ts).
  const guidanceId = block.round?.toolName === 'ask_human' && typeof block.round.guidanceId === 'string' ? block.round.guidanceId : '';
  if (guidanceId) node.dataset.guidanceId = guidanceId;
  else delete node.dataset.guidanceId;
  const guidanceMode = block.round?.guidanceType;
  const questionRound = block.round;
  if (questionRound && guidanceId && isGuidanceAnswerMode(guidanceMode) && bodyState.choices) {
    disposeLazyToolResult(node); bodyState.detach?.(); bodyState.detach = undefined;
    bodyState.rich ??= node.ownerDocument.createElement('div');
    // Shared summary/effect owners may add siblings. Keep the mounted form in
    // place on compatible updates so those siblings never cause focus loss.
    let header = node.querySelector<HTMLElement>(':scope > .hg-question-summary');
    if (node.dataset.rendererMode !== 'native-choice' || bodyState.rich.parentNode !== node || !header) {
      header = node.ownerDocument.createElement('div');
      node.replaceChildren(header, bodyState.rich);
    }
    paintQuestionSummary(header, questionRound, ports);
    resetManagedHtml(node);
    node.dataset.rendererMode = 'native-choice';
    const questionTitle = ports.localizedText?.('rich.question', 'Question') ?? 'Question';
    const payload = {
      version: 1 as const,
      title: questionTitle,
      blocks: [guidancePromptBlock(guidanceMode, guidanceId, questionTitle)],
    };
    const renderOptions = {
      conversationId: turn.source.conversationId,
      choices: bodyState.choices,
      renderMarkdown: (source: string) => ports.renderSafeMarkdownHtml(source),
      interactionSnapshot: JSON.stringify([turn.status, questionRound.status, questionRound.guidanceResponse]),
      text: (key: string, fallback: string) => ports.localizedText?.(key, fallback) ?? fallback,
    };
    if (loadedRichTool) {
      if (bodyState.pendingChoice) {
        bodyState.pendingChoice.controller.abort();
        bodyState.pendingChoice = undefined;
      }
      loadedRichTool.renderer.renderRichResponse(bodyState.rich, payload, renderOptions);
    } else {
      let pending = bodyState.pendingChoice;
      if (!pending || pending.guidanceId !== guidanceId) {
        pending?.controller.abort();
        const controller = new AbortController();
        const prefetched = bodyState.choices.load(guidanceId, controller.signal);
        pending = {
          guidanceId,
          controller,
          prefetched,
          token: 0,
          run: () => {},
        };
        bodyState.pendingChoice = pending;
      }
      const nextToken = pending.token + 1;
      pending.token = nextToken;
      const baseChoices = bodyState.choices;
      const richHost = bodyState.rich;
      pending.run = (mod) => {
        if (bodyState.disposed || bodyState.pendingChoice !== pending || pending.token !== nextToken) return;
        let primed: ReturnType<ChoicePorts['load']> | null = pending.prefetched;
        const onceChoices: ChoicePorts = {
          ...baseChoices,
          load: (id, signal) => {
            if (primed && id === guidanceId) {
              const ready = primed;
              primed = null;
              if (signal.aborted) pending.controller.abort();
              else signal.addEventListener('abort', () => pending.controller.abort(), { once: true });
              return ready;
            }
            return baseChoices.load(id, signal);
          },
        };
        bodyState.pendingChoice = undefined;
        mod.renderer.renderRichResponse(richHost, payload, { ...renderOptions, choices: onceChoices });
      };
      void loadRichToolModules().then((mod) => pending?.run(mod)).catch(() => undefined);
    }
    return;
  }

  const mountRich = (): void => {
    const results = Array.isArray(block.round?.results) ? block.round.results.slice(0, 16) : [];
    const candidates = [loaded, block.result, block.round?.result, block.round?.toolContent, ...results];
    const toolName = String(block.round?.toolName ?? '');
    if (!mayHaveRichToolResult(candidates, toolName)) {
      bodyState.pendingRichToken = (bodyState.pendingRichToken ?? 0) + 1;
      if (bodyState.rich) { disposeRichResponseIfLoaded(bodyState.rich); bodyState.rich.remove(); bodyState.rich = undefined; }
      return;
    }
    const apply = (mod: RichToolModules): void => {
      const value = mod.toolResult.projectRichToolResult(candidates, toolName);
      if (value === null) {
        if (bodyState.rich) { mod.renderer.disposeRichResponse(bodyState.rich); bodyState.rich.remove(); bodyState.rich = undefined; }
        return;
      }
      bodyState.rich ??= node.ownerDocument.createElement('div');
      bodyState.rich.dataset.toolRichResponse = 'true';
      mod.renderer.renderRichResponse(bodyState.rich, value, {
        conversationId: turn.source.conversationId,
        surfaceContext: turn.source.conversationId && turn.turnId ? { conversationId: turn.source.conversationId, turnId: turn.turnId } : undefined,
        choices: bodyState.choices,
        previewImage: ports.previewImage,
        text: (key, fallback) => ports.localizedText?.(key, fallback) ?? fallback,
      });
      node.append(bodyState.rich);
    };
    const token = (bodyState.pendingRichToken ?? 0) + 1;
    bodyState.pendingRichToken = token;
    if (loadedRichTool) {
      apply(loadedRichTool);
      return;
    }
    void loadRichToolModules().then((mod) => {
      if (bodyState.disposed || !node.isConnected || bodyState.pendingRichToken !== token) return;
      apply(mod);
    }).catch(() => undefined);
  };
  bodyState.rich?.remove();
  const open = node.querySelector<HTMLDetailsElement>('.ptool-result-block')?.open;
  let displayedBlock = block;
  if (block.round) {
    const round = { ...block.round,
      _deferToolResultBody: !bodyState.materialized && !open };
    if (loaded !== undefined) {
      delete round._snapshotToolResult;
      round.toolContent = loaded;

      const results = loadedToolResultResults(node, reference);
      if (results !== undefined) round.results = results;
      // Commands retain one native disclosure after hydration; this marker is
      // display-only and is never written to the authoritative round.
      if (round.toolName === 'run_command' || round.toolName === 'code_exec') {
        Object.assign(round, { _displayToolResultReference: reference });
      }
    }
    displayedBlock = { ...block, round };
  }
  const richHtml = ports.renderToolBlockHtml?.(displayedBlock, turn) ?? '';
  if (richHtml) {
    node.dataset.rendererMode = 'rich';
    if (setManagedRichHtml(node, richHtml)) mountToolResourceOfferFields(node);
    mountToolDiffReview(node, displayedBlock, turn,
      (key, fallback) => ports.localizedText?.(key, fallback) ?? fallback);
    bodyState.detach?.();

    mountRich();
    bodyState.detach = undefined;
    if (node.querySelector('[data-tool-card]')) {
      bodyState.unsubscribeCard = ports.subscribeToolCards?.(() => renderToolBlock(node, block, turn, ports));
    }
    const details = node.querySelector<HTMLDetailsElement>('.ptool-result-block');
    if (details?.querySelector('[data-deferred-tool-body]')) {
      const reveal = (): void => {
        if (!details.open) return;
        bodyState.materialized = true;
        renderToolBlock(node, block, turn, ports);
      };
      details.addEventListener('toggle', reveal);
      bodyState.detach = () => details.removeEventListener('toggle', reveal);
      if (details.open) reveal();
    }
    bindLazyToolResult(node, reference, () => renderToolBlock(node, block, turn, ports), {
      loading: () => ports.localizedText?.('common.loading', 'Loading…') ?? 'Loading…',
      retry: () => ports.localizedText?.('tool.resultRetry', 'Retry') ?? 'Retry',
      failure: stale => stale
        ? ports.localizedText?.('tool.resultStale', 'This message changed. Reopen the conversation.')
          ?? 'This message changed. Reopen the conversation.'
        : ports.localizedText?.('tool.resultLoadFailed', 'Could not load output. Please retry.')
          ?? 'Could not load output. Please retry.',
    }, ports.loadToolResult);
    return;
  }
  disposeLazyToolResult(node);
  bodyState.detach?.();
  const priorOpen = node.dataset.rendererMode === 'fallback'
    ? (node.querySelector('details')?.open ?? false)
    : false;
  node.dataset.rendererMode = 'fallback';
  resetManagedHtml(node);
  const status = block.result?.status || block.round?.status || '';
  const card = buildToolFallbackCard(node.ownerDocument, {

    resourceRound: block.round,
    title: typeof block.round?.query === 'string' && block.round.query.trim()
      ? block.round.query : block.name || block.round?.toolName || 'Tool',
    status: typeof status === 'string' ? status : String(status),
    sections: [
      { label: 'Input', text: displayJson(block.input) },
      {
        label: 'Result',
        text: typeof block.round?.toolContent === 'string'
          ? block.round.toolContent : displayJson(block.result?.content ?? block.result),
      },
    ],
  });
  card.open = priorOpen;
  node.replaceChildren(card);

  mountRich();
}

function renderProgramBlockContent(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'program' }>,
  turn: ConversationTurnViewModel,
  ports: ClassicConversationRendererPorts,
): void {
  node.className = 'conversation-block conversation-block--program';
  const reference = block.round?._snapshotToolResult;
  const loaded = loadedToolResult(node, reference);
  let displayedBlock = block;
  if (loaded !== undefined && block.round) {
    const round = { ...block.round };
    delete round._snapshotToolResult;
    round.toolContent = loaded;
    if (round._programSynthetic) {
      let parsed: unknown = loaded;
      if (loaded.length <= 65_536) {
        try { parsed = JSON.parse(loaded) as unknown; } catch { /* Plain text stays exact. */ }
      }
      round.programResult = parsed;
    }
    displayedBlock = { ...block, round };
  }
  const richHtml = ports.renderToolBlockHtml?.(displayedBlock, turn) ?? '';
  if (richHtml) {
    node.dataset.rendererMode = 'rich';
    setManagedRichHtml(node, richHtml);
  } else {
    node.dataset.rendererMode = 'fallback';
    setManagedRichHtml(node, programExecutionCardHtml(
      displayedBlock.round, (key, fallback, values) => textFor(ports, key, fallback, values),
      false, Boolean(ports.debugEnabled?.()),
    ));
  }
  if (reference) {
    bindLazyToolResult(node, reference, () => renderProgramBlock(node, block, turn, ports), {
      loading: () => textFor(ports, 'common.loading', 'Loading…'),
      retry: () => textFor(ports, 'tool.resultRetry', 'Retry'),
      failure: stale => textFor(ports, stale ? 'tool.resultStale' : 'tool.resultLoadFailed',
        stale ? 'This message changed. Reopen the conversation.' : 'Could not load output. Please retry.'),
    }, ports.loadToolResult);
  } else {
    disposeLazyToolResult(node);
  }
}

/** Program cards show technical details only in debug mode, so a toggle repaints them like tool cards. */
function subscribeProgramCard(node: HTMLElement, repaint: () => void, ports: ClassicConversationRendererPorts): void {
  const unsubscribeCard = ports.subscribeToolCards?.(repaint);
  if (unsubscribeCard) toolBodies.set(node, { materialized: false, unsubscribeCard });
}

/** An injection thumbnail whose original bytes cannot load (deleted, expired
 * or corrupted attachment) states so honestly instead of leaving the
 * browser's broken-image glyph and raw alt text in the row. */
function degradeFailedInjectionImages(
  node: HTMLElement,
  ports: ClassicConversationRendererPorts,
): void {
  for (const image of node.querySelectorAll<HTMLImageElement>('.sw-inject-img-thumb img')) {
    if (image.dataset.injectionImageFallback === 'bound') continue;
    image.dataset.injectionImageFallback = 'bound';
    image.addEventListener('error', () => {
      const tile = image.closest<HTMLElement>('.sw-inject-img-thumb');
      if (!tile) return;
      const caption = tile.getAttribute('aria-label') || image.alt || 'Image attachment';
      const note = `${caption} — ${textFor(ports, 'rich.imageError', 'Image unavailable.')}`;
      const placeholder = tile.ownerDocument.createElement('span');
      placeholder.className = 'msg-img-thumb sw-inject-img-thumb placeholder sw-inject-img-placeholder';
      placeholder.setAttribute('role', 'img');
      placeholder.title = note;
      placeholder.setAttribute('aria-label', note);
      const icon = tile.ownerDocument.createElement('span');
      icon.className = 'msg-img-placeholder-icon';
      icon.setAttribute('aria-hidden', 'true');
      icon.textContent = 'IMG';
      placeholder.append(icon);
      const size = tile.querySelector('.msg-img-size');
      if (size) placeholder.append(size);
      tile.replaceWith(placeholder);
    }, { once: true });
  }
}

export function renderInjectionBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'injections' }>,
  turn: ConversationTurnViewModel,
  ports: ClassicConversationRendererPorts,
): void {
  node.className = `conversation-block conversation-block--injections conversation-injection--${
    block.channel}`;
  const richHtml = ports.renderInjectionBlockHtml?.(block, turn) ?? '';
  if (richHtml) {
    node.dataset.rendererMode = 'rich';
    setManagedRichHtml(node, richHtml);
    degradeFailedInjectionImages(node, ports);
    return;
  }
  if (node.dataset.rendererMode !== 'fallback') {
    node.replaceChildren();
    resetManagedHtml(node);
    node.dataset.rendererMode = 'fallback';
  }
  const details = node.ownerDocument.createElement('details');
  details.className = 'conversation-injection-fallback';
  details.open = preserveDetailsOpen(node, false);
  const summary = node.ownerDocument.createElement('summary');
  summary.textContent = `${block.channel} · ${block.items.length}`;
  const content = node.ownerDocument.createElement('pre');
  content.textContent = JSON.stringify(block.items[0] ?? {}, null, 2);
  details.append(summary, content);
  node.replaceChildren(details);
}

/** The question itself reads in the body; its row names the request and its
 * state, so a long question is never repeated as a wrapped one-line title. */
function paintQuestionSummary(
  header: HTMLElement,
  round: NonNullable<Extract<ConversationBlockViewModel, { kind: 'tool' }>['round']>,
  ports: ClassicConversationRendererPorts,
): void {
  header.className = 'conversation-tool-summary hg-question-summary';
  const doc = header.ownerDocument;
  const title = header.querySelector<HTMLElement>(':scope > .ptool-text') ?? doc.createElement('span');
  title.className = 'ptool-text';
  const label = textFor(ports, 'project.hgPanelTitle', 'The AI needs your guidance');
  if (title.textContent !== label) title.textContent = label;
  if (!title.parentNode) header.prepend(title);
  const nonBlocking = round.guidanceBlocking === false;
  const withdrawn = Boolean(round.guidanceWithdrawn);
  const confirmed = nonBlocking && Boolean(round.guidanceDefaultAccepted);
  const badgeText = confirmed
    ? textFor(ports, 'toolHumanGuidance.defaultConfirmedBadge', 'Default confirmed by you')
    : withdrawn
    ? textFor(ports, 'toolHumanGuidance.withdrawnBadge', 'Withdrawn by the lead · an answer still counts')
    : nonBlocking
    ? textFor(ports, 'toolHumanGuidance.nonBlockingBadge', 'Not blocking · reply anytime')
    : round.status === 'awaiting_human' ? textFor(ports, 'project.hgWaitingReply', 'Awaiting reply') : '';
  let badge = header.querySelector<HTMLElement>(':scope > .ptool-badge');
  if (!badgeText) { badge?.remove(); return; }
  badge ??= doc.createElement('span');
  badge.className = `ptool-badge ${nonBlocking || withdrawn ? 'ptool-badge-info' : 'ptool-badge-warn'}`;
  if (badge.textContent !== badgeText) badge.textContent = badgeText;
  if (badge.parentNode !== header) title.after(badge);
}

export function renderToolBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'tool' }>,
  turn: ConversationTurnViewModel,
  ports: ClassicConversationRendererPorts,
): void {
  renderToolBlockContent(node, block, turn, ports);
  decorateToolSummary(node, block);
  renderToolEffectNotice(node, block.effectNotice === undefined
    ? toolEffectNotice(block.round?.executionEffect, turn.status, block.round?.status) : block.effectNotice,
    ports, block.round?.executionEffect, headerNamesUnknownEffect(node));
}

/** Only the block's own header counts; nested child rows have their own. */
function headerNamesUnknownEffect(node: HTMLElement): boolean {
  return Boolean(node.querySelector('summary')
    ?.querySelector('[data-tool-effect-outcome="unknown"]'));
}

export function renderProgramBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'program' }>,
  turn: ConversationTurnViewModel,
  ports: ClassicConversationRendererPorts,
): void {
  disposeToolBody(node);
  renderProgramBlockContent(node, block, turn, ports);
  subscribeProgramCard(node, () => renderProgramBlock(node, block, turn, ports), ports);
  decorateToolSummary(node, block);
  renderToolEffectNotice(node, block.effectNotice === undefined
    ? toolEffectNotice(block.round?.executionEffect, turn.status, block.round?.status) : block.effectNotice,
    ports, block.round?.executionEffect, headerNamesUnknownEffect(node));
}
