/**
 * Text, thinking and translation alternative DOM projections.
 * Owns deferred reasoning-body disclosure and its explicit disposal.
 * Entry points: renderBackgroundCompletion, renderTextBlock, disposeRichMarkdown,
 * disposeThinkingBody, renderThinkingBlock.
 * Dependencies: conversation-sync.generated, conversation-view-model, ports,
 * stable-dom, icons, localized-copy.
 */
import { disposeRichMarkdownIfLoaded, hasRichResponseFence } from '../../../rich-response/detect';
import {
  disposeTurnEvidenceIfLoaded,
  evidenceLedgerSignature,
  hasMutatedProseEvidenceIfLoaded,
  isInlineEvidenceCurrentIfLoaded,
  resolveTurnEvidence,
} from '../../../rich-response/evidence-signature';

type RichMarkdownModule = typeof import('../../../rich-response/markdown');
let loadedRichMarkdown: RichMarkdownModule | null = null;
let loadingRichMarkdown: Promise<RichMarkdownModule> | null = null;
const pendingRichMarkdownMounts = new WeakMap<HTMLElement, () => void>();
const richMarkdownMountedHosts = new WeakSet<HTMLElement>();

export function disposeRichMarkdown(host: HTMLElement): void {
  pendingRichMarkdownMounts.delete(host);
  richMarkdownMountedHosts.delete(host);
  disposeTextEvidence(host);
  disposeRichMarkdownIfLoaded(host);
}

function scheduleLazyRichMarkdown(body: HTMLElement, run: (mod: RichMarkdownModule) => void): void {
  if (loadedRichMarkdown) {
    run(loadedRichMarkdown);
    return;
  }
  pendingRichMarkdownMounts.set(body, () => {
    if (loadedRichMarkdown && body.isConnected) run(loadedRichMarkdown);
  });
  if (!loadingRichMarkdown) {
    const pending = import('../../../rich-response/markdown').then((mod) => {
      loadedRichMarkdown = mod;
      return mod;
    }).catch((error: unknown) => {
      if (loadingRichMarkdown === pending) loadingRichMarkdown = null;
      throw error;
    });
    loadingRichMarkdown = pending;
  }
  void loadingRichMarkdown.then(() => {
    const latest = pendingRichMarkdownMounts.get(body);
    if (latest) {
      pendingRichMarkdownMounts.delete(body);
      latest();
    }
  }).catch(() => undefined);
}

type EvidencePresenterModule = typeof import('../../../rich-response/evidence-presenter');
let loadedEvidencePresenter: EvidencePresenterModule | null = null;
let loadingEvidencePresenter: Promise<EvidencePresenterModule> | null = null;
const pendingEvidenceMounts = new WeakMap<HTMLElement, () => void>();

// Plain Markdown can own citations and a document-level drawer before any
// rich fence loads. A replay can also withdraw evidence on a connected body.
function disposeTextEvidence(body: HTMLElement): void {
  pendingEvidenceMounts.delete(body);
  disposeTurnEvidenceIfLoaded(body);
}

function removeEvidenceFooter(node: HTMLElement): void {
  directClassChild(node, 'rich-evidence-media-auto')?.remove();
  directClassChild(node, 'rich-sources-bar')?.remove();
}

function scheduleLazyTurnEvidenceMount(body: HTMLElement, run: (mod: EvidencePresenterModule) => void): void {
  if (loadedEvidencePresenter) {
    pendingEvidenceMounts.delete(body);
    run(loadedEvidencePresenter);
    return;
  }
  pendingEvidenceMounts.set(body, () => {
    if (loadedEvidencePresenter && body.isConnected) run(loadedEvidencePresenter);
  });
  if (!loadingEvidencePresenter) {
    const pending = import('../../../rich-response/evidence-presenter').then((mod) => {
      loadedEvidencePresenter = mod;
      return mod;
    }).catch((error: unknown) => {
      if (loadingEvidencePresenter === pending) loadingEvidencePresenter = null;
      throw error;
    });
    loadingEvidencePresenter = pending;
  }
  void loadingEvidencePresenter.then(() => {
    const latest = pendingEvidenceMounts.get(body);
    if (latest) {
      pendingEvidenceMounts.delete(body);
      latest();
    }
  }).catch(() => undefined);
}
import type { BackgroundCommandCompletion } from '../../../api/conversation-sync.generated';
import {
  type ConversationBlockViewModel,
  type ConversationTurnViewModel,
} from '../../presentation/conversation-view-model';
import type { ClassicConversationRendererPorts } from './ports';
import { iconHtml } from '../../../icons';
import {
  directClassChild,
  setManagedHtml,
  setStreamingMarkdownHtml,
  setCompletedMarkdownHtml,
  resetManagedHtml,
  setStableAttribute,
  setStableData,
  setStableText,
  preserveDetailsOpen,
  endAnchoredScroller,
  type EndAnchoredScroller,
} from './stable-dom';
import {
  disclosureChevron,
  actionIcon,
} from './icons';
import { textFor } from './localized-copy';
import { updateAnswerNavigation } from './answer-navigation';
import { coordinatorReportKind } from '../../presentation/view-model/report-placement';
import { isCoordinatorIdleWaitProse } from '../../presentation/lead-signal-classification';

function setStableClass(node: HTMLElement, className: string): void {
  if (node.className !== className) node.className = className;
}

export function renderBackgroundCompletion(
  node: HTMLElement,
  completion: BackgroundCommandCompletion,
  ports: ClassicConversationRendererPorts,
): void {
  const document = node.ownerDocument;
  let details = directClassChild<HTMLDetailsElement>(node, 'bgcmd-details');
  if (details?.dataset.commandId !== completion.commandId) {
    details = document.createElement('details');
    details.className = 'bgcmd-details';
    details.dataset.commandId = completion.commandId;
    node.replaceChildren(details);
  }
  // Queue rank/count changes are not new evidence. Retain native reader nodes
  // and replace text only when its value changes; unchanged selections survive.
  const part = (parent: HTMLElement, name: string, tag: string): HTMLElement => {
    let child = directClassChild<HTMLElement>(parent, name);
    if (!child) {
      child = document.createElement(tag);
      child.className = name;
      parent.appendChild(child);
    }
    return child;
  };
  const setText = (target: HTMLElement, value: string): void => {
    if (target.textContent !== value) target.textContent = value;
  };
  const summary = part(details, 'bgcmd-summary', 'summary');
  setText(part(summary, 'bgcmd-output-label', 'span'),
    `${textFor(ports, 'bgCommand.output', 'Command result')} · `);
  setText(part(summary, 'bgcmd-id', 'code'), completion.commandId.slice(0, 128));
  if (!directClassChild(summary, 'bgcmd-chevron')) {
    summary.appendChild(disclosureChevron(document, 'bgcmd-chevron'));
  }
  setText(part(details, 'bgcmd-command', 'pre'), completion.command.slice(0, 2000));
  setText(part(details, 'sw-card-raw-pre', 'pre'), completion.resultPreview.slice(0, 2000)
    || textFor(ports, 'bgCommand.noPayload', 'No result available.'));
  if (completion.resultTruncated || completion.resultPreview.length > 2000) {
    setText(part(details, 'bgcmd-note', 'p'),
      textFor(ports, 'bgCommand.truncated', 'Output preview truncated.'));
  } else directClassChild(details, 'bgcmd-note')?.remove();
}

export function renderTextBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'text' }>,
  ports: ClassicConversationRendererPorts,
  turn?: ConversationTurnViewModel,
): void {
  setStableClass(node, 'conversation-block conversation-block--text message-body');
  setStableData(node, 'deliverable', String(block.deliverable));
  setStableData(node, 'terminal', String(block.terminal));
  const completion = turn?.source.projection.backgroundCommand;
  let body = directClassChild<HTMLElement>(node, 'md-content');
  if (completion) {
    if (body) disposeRichMarkdown(body);
    renderBackgroundCompletion(node, completion, ports);
    let label = directClassChild<HTMLElement>(node, 'bgcmd-label');
    if (!label) {
      label = node.ownerDocument.createElement('p');
      label.className = 'bgcmd-label';
      node.prepend(label);
    }
    const text = textFor(ports, 'bgCommand.freshTurn',
      'Background command finished · submitted as turn input');
    setStableText(label, text);
    return;
  }
  if (!body) {
    body = node.ownerDocument.createElement('div');
    node.prepend(body);
  } else if (node.firstElementChild !== body
      && !body.previousElementSibling?.classList.contains('conversation-answer-label')) {
    // The answer rubric is allowed before prose. Moving a retained Markdown
    // body just to put it back would blur focused code/table controls on replay.
    node.prepend(body);
  }
  setStableClass(body, 'md-content');
  if (block.terminal && isCoordinatorIdleWaitProse(block.markdown, turn)) {
    disposeRichMarkdown(body);
    removeEvidenceFooter(node);
    resetManagedHtml(body);
    const status = node.ownerDocument.createElement('p');
    status.className = 'conversation-coordinator-idle-wait';
    status.textContent = textFor(ports, 'conversation.coordinatorIdleWait',
      'Waiting for Workers. It will continue automatically when a result settles, a delivery changes, or a message arrives.');
    status.title = block.markdown;
    body.replaceChildren(status);
    directClassChild<HTMLElement>(node, 'conversation-answer-label')?.remove();
    directClassChild<HTMLElement>(node, 'conversation-block-copy')?.remove();
    return;
  }
  const turnLive = turn?.status === 'pending' || turn?.status === 'running';
  const terminalAnswer = Boolean(block.terminal) && !turnLive;
  // Archived pre-tool narration segments (terminal: false) and all prose on
  // settled turns have completed streaming and must receive full hljs + KaTeX.
  const completedText = !turnLive || !block.terminal;
  const setBodyHtml = completedText ? setCompletedMarkdownHtml : setStreamingMarkdownHtml;
  const ledger = turn?.actor === 'human' ? null : resolveTurnEvidence(turn?.source.projection);
  const evidenceSig = turn?.actor === 'human' ? '' : evidenceLedgerSignature(turn?.source.projection);
  if (turn?.actor === 'human') {
    disposeRichMarkdown(body);
  }
  const markdownSource = block.displayMarkdown ?? block.markdown;
  const hasRichFence = turn?.actor !== 'human' && hasRichResponseFence(block.markdown);
  let renderedRichFence = false;
  if (hasRichFence) {
    if (loadedRichMarkdown) {
      pendingRichMarkdownMounts.delete(body);
      renderedRichFence = loadedRichMarkdown.renderRichMarkdown(
        body, block.markdown, completedText, ports, turn?.source.conversationId, turn?.turnId,
      );
      if (renderedRichFence) richMarkdownMountedHosts.add(body);
    } else {
      const convId = turn?.source.conversationId;
      const turnId = turn?.turnId;
      const rawMd = block.markdown;
      scheduleLazyRichMarkdown(body, (mod) => {
        if (mod.renderRichMarkdown(body, rawMd, completedText, ports, convId, turnId)) {
          richMarkdownMountedHosts.add(body);
          // The lazy mount replaced the fallback prose after the toolbar painted.
          const toolbar = directClassChild<HTMLElement>(node, 'conversation-answer-label');
          if (toolbar) updateAnswerNavigation(toolbar, body, ports, 'rich');
        }
      });
    }
  } else {
    pendingRichMarkdownMounts.delete(body);
    if (richMarkdownMountedHosts.has(body)) {
      disposeRichMarkdown(body);
      body.replaceChildren();
      resetManagedHtml(body);
    }
  }
  const evidenceScope = `${turn?.source.conversationId ?? ''}:${turn?.turnId ?? ''}:${block.blockId}`;
  const proseSignature = `${markdownSource}\u0000${completedText ? '1' : '0'}\u0000${renderedRichFence ? 'R' : 'M'}`;
  if (!renderedRichFence) {
    const inlineAlreadyCurrent = turn?.actor !== 'human'
      && isInlineEvidenceCurrentIfLoaded(body, evidenceScope, proseSignature, evidenceSig);
    if (!inlineAlreadyCurrent) {
      const html = ports.renderSafeMarkdownHtml(
        markdownSource,
        {
          ...(turn?.actor === 'human' ? { escapeRawHtml: true } : {}),
          /* Live streaming text (including text:terminal while the Turn is still
           * running) uses the streaming hot path: skip hljs/KaTeX per frame; the
           * terminal settlement re-render restores both. */
          ...(!completedText ? { streaming: true } : {}),
        },
      );
      if (hasMutatedProseEvidenceIfLoaded(body)) {
        resetManagedHtml(body);
      }
      setBodyHtml(body, html);
    }
  }
  if (turn?.actor !== 'human' && ledger) {
    scheduleLazyTurnEvidenceMount(body, (mod) => {
      mod.mountTurnEvidence(
        node,
        body,
        ledger,
        {
          scope: evidenceScope,
          proseSignature,
          evidenceSignature: evidenceSig,
          terminal: terminalAnswer,
          deliverable: Boolean(block.deliverable),
        },
        {
          text: (key, fallback) => ports.localizedText?.(key, fallback) ?? fallback,
          previewImage: ports.previewImage,
          resolveMediaUrl: ports.resolveMediaUrl,
        },
      );
    });
  } else {
    disposeTextEvidence(body);
    removeEvidenceFooter(node);
  }
  renderTranslationAlternative(node, block, ports);
  let answerLabel = directClassChild<HTMLElement>(node, 'conversation-answer-label');
  // A Coordinator report is a message to the owner, not a reply's answer.
  if (block.deliverable && turn?.role === 'assistant' && !coordinatorReportKind(turn.kind)) {
    if (!answerLabel) {
      answerLabel = node.ownerDocument.createElement('div');
      answerLabel.className = 'conversation-answer-label';
    }
    updateAnswerNavigation(answerLabel, body, ports, renderedRichFence ? 'rich' : 'plain');
    if (answerLabel.nextElementSibling !== body) node.insertBefore(answerLabel, body);
  } else answerLabel?.remove();
  /* Assistant text blocks carry their own copy affordance: the turn-level
   * Copy only holds the final answer (projection.content), so mid-turn
   * prose between tool calls would otherwise have no copy path at all.
   * Human bubbles are exempt: their single text block IS the turn content,
   * so the action-bar Copy covers it and the floating button only overlaps
   * the message text. */
  let copy = directClassChild<HTMLButtonElement>(node, 'conversation-block-copy');
  if (turn?.actor === 'human') {
    copy?.remove();
    return;
  }
  if (!copy) {
    copy = node.ownerDocument.createElement('button');
    copy.type = 'button';
    copy.dataset.conversationAction = 'copy-block';
    const icon = actionIcon(node.ownerDocument, 'copy');
    if (icon) copy.appendChild(icon);
  }
  setStableClass(copy, 'msg-action-btn conversation-block-copy'
    + ' conversation-action--copy-block');
  const copyLabel = textFor(ports, 'msgAction.copy', 'Copy');
  if (copy.title !== copyLabel) copy.title = copyLabel;
  setStableAttribute(copy, 'aria-label', copyLabel);
  if (node.lastElementChild !== copy) node.appendChild(copy);
}

/** Large completed folds own their parsing work only while the reader opens
 * them. Small folds stay eager; active streaming always keeps its live body.
 * State belongs to a keyed block node and is retired by the Surface. */
const DEFERRED_REASONING_MIN_CHARACTERS = 4096;

interface ThinkingBodyRenderState {
  details: HTMLDetailsElement;
  body: HTMLElement;
  appliedMarkdown: string | null;
  appliedStreaming: boolean | null;
  /** Newest-first reading: every opening rests at the end. */
  end: EndAnchoredScroller;
  render(): void;
  dispose(): void;
}

const thinkingBodyRenderStates = new WeakMap<HTMLElement, ThinkingBodyRenderState>();

export function disposeThinkingBody(node: HTMLElement): void {
  thinkingBodyRenderStates.get(node)?.dispose();
  thinkingBodyRenderStates.delete(node);
}

export function renderThinkingBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'thinking' }>,
  ports: ClassicConversationRendererPorts,
): void {
  setStableClass(node, 'conversation-block conversation-block--thinking');
  const document = node.ownerDocument;
  let details = directClassChild<HTMLDetailsElement>(node, 'thinking-block');
  if (!details) {
    details = document.createElement('details');
    details.open = !block.terminal;
    node.prepend(details);
  } else if (node.firstElementChild !== details) {
    node.prepend(details);
  }
  setStableClass(details, 'thinking-block');
  /* Streaming blocks are created open; once the reasoning closes (next round
   * starts or the turn settles) collapse them again so finished thinking
   * never towers over the answer. A grouped reply merges every round into
   * this one disclosure, so it re-enters 'active' each round: only an
   * automatic opening collapses; the reader's own toggle stays put. */
  const wasActive = details.dataset.state === 'active';
  if (block.terminal && wasActive && details.dataset.readerChoice !== 'true') details.open = false;
  setStableData(details, 'state', block.terminal ? 'complete' : 'active');
  let summary = directClassChild<HTMLElement>(details, 'thinking-header');
  if (!summary) {
    summary = document.createElement('summary');
    const owner = details;
    summary.addEventListener('click', () => { owner.dataset.readerChoice = 'true'; });
    details.prepend(summary);
  }
  setStableClass(summary, 'thinking-header');
  let glyph = directClassChild<HTMLElement>(summary, 'thinking-icon');
  if (!glyph) {
    glyph = document.createElement('span');
    glyph.className = 'thinking-icon';
    glyph.setAttribute('aria-hidden', 'true');
    summary.prepend(glyph);
  }
  setManagedHtml(glyph, iconHtml('brain'));
  let label = directClassChild<HTMLElement>(summary, 'thinking-label');
  if (!label) {
    label = document.createElement('span');
    summary.appendChild(label);
  }
  setStableClass(label, 'thinking-label');
  const labelText = block.terminal
    ? textFor(ports, 'stream.thinking.done', 'Thinking Process')
    : textFor(ports, 'stream.thinking.active', 'Thinking…');
  setStableText(label, labelText);
  setStableAttribute(label, 'aria-live', block.terminal ? null : 'polite');
  let toggle = directClassChild<HTMLElement>(summary, 'thinking-toggle');
  if (!toggle) {
    toggle = disclosureChevron(document, 'thinking-toggle');
    summary.appendChild(toggle);
  } else if (!toggle.classList.contains('conversation-disclosure-chevron')) {
    const replacement = disclosureChevron(document, 'thinking-toggle');
    toggle.replaceWith(replacement);
    toggle = replacement;
  }
  let content = directClassChild<HTMLElement>(details, 'thinking-content');
  if (!content) {
    content = document.createElement('div');
    details.appendChild(content);
  }
  setStableClass(content, 'thinking-content');
  // The open body is a bounded scroller; keyboard readers need to reach it.
  if (content.tabIndex !== 0) content.tabIndex = 0;
  setStableAttribute(content, 'role', 'region');
  setStableAttribute(content, 'aria-label', labelText);
  const scroller = content;
  let body = directClassChild<HTMLElement>(content, 'thinking-text');
  if (!body) {
    body = document.createElement('div');
    content.appendChild(body);
  }
  setStableClass(body, 'thinking-text thinking-md md-content');
  const markdown = block.displayMarkdown ?? block.markdown;
  const streaming = !block.terminal;
  let state = thinkingBodyRenderStates.get(node);
  if (!state || state.details !== details || state.body !== body) {
    disposeThinkingBody(node);
    const disclosure = details;
    const next: ThinkingBodyRenderState = {
      details, body, appliedMarkdown: null, appliedStreaming: null,
      end: endAnchoredScroller(scroller, body),
      render() {},
      dispose() {
        disclosure.removeEventListener('toggle', onToggle);
        next.end.dispose();
        next.render = () => {};
      },
    };
    const onToggle = (): void => {
      if (!disclosure.open) return;
      next.render();
      next.end.pin();
    };
    disclosure.addEventListener('toggle', onToggle);
    state = next;
    thinkingBodyRenderStates.set(node, state);
  }
  const current = state;
  const target = body;
  current.render = () => {
    if (current.appliedMarkdown === markdown
        && current.appliedStreaming === streaming) return;
    const setBodyHtml = streaming ? setStreamingMarkdownHtml : setCompletedMarkdownHtml;
    setBodyHtml(target, ports.renderSafeMarkdownHtml(
      markdown, streaming ? { streaming: true } : undefined,
    ));
    current.appliedMarkdown = markdown;
    current.appliedStreaming = streaming;
    delete target.dataset.deferredReasoning;
    current.end.follow();
  };
  if (block.terminal && !details.open
      && markdown.length > DEFERRED_REASONING_MIN_CHARACTERS) {
    // A closed fold may receive a newer projection or translation. Retain
    // unchanged materialized content, but never show stale text on reopening.
    if (current.appliedMarkdown !== markdown
        || current.appliedStreaming !== streaming) {
      target.replaceChildren();
      resetManagedHtml(target);
      current.appliedMarkdown = null;
      current.appliedStreaming = null;
      target.dataset.deferredReasoning = 'true';
    }
  } else {
    current.render();
  }
  renderTranslationAlternative(node, block, ports);
}

/** Plain text only: recorded model IDs never cross the Markdown/HTML boundary. */
function renderTranslationModel(
  parent: HTMLElement,
  model: string | undefined,
  ports: ClassicConversationRendererPorts,
  className: string,
  visible: boolean,
): void {
  let badge = directClassChild<HTMLElement>(parent, className);
  if (!visible) { badge?.remove(); return; }
  if (!badge) {
    badge = parent.ownerDocument.createElement('span');
    badge.classList.add('bilingual-model', className);
    parent.appendChild(badge);
  }
  const label = model?.trim()
    ? textFor(ports, 'chat.translationModel', 'Translated by {model}', { model })
    : textFor(ports, 'chat.translationModelUnknown', 'Translation model not reported');
  setStableText(badge, label);
  if (badge.title !== label) badge.title = label;
}

function renderTranslationAlternative(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'text' | 'thinking' }>,
  ports: ClassicConversationRendererPorts,
): void {
  let details = directClassChild<HTMLDetailsElement>(node, 'bilingual-block');

  // A translated answer needs attribution outside its closed Original fold.
  // With no alternate body (e.g. a reloaded translated input lacking its
  // original), retain the canonical receipt without inventing a disclosure.
  // The Turn's one translation receipt rides its answer or input; mid-turn
  // narration never repeats it under every paragraph.
  renderTranslationModel(node, block.kind === 'text' ? block.translationModel : undefined,
    ports, 'bilingual-attribution', block.kind === 'text'
      && (block.terminal || block.deliverable)
      && ((block.displayMode === 'translated' && Boolean(block.translatedMarkdown?.trim()))
        || Boolean(block.inputTranslationCompleted)));

  const attribution = directClassChild<HTMLElement>(node, 'bilingual-attribution');
  const answer = directClassChild<HTMLElement>(node, 'md-content');
  if (attribution && answer && answer.nextSibling !== attribution) answer.after(attribution);
  /* Only the deliverable answer carries the per-block original/translation
   * alternative. Mid-turn narration and thinking follow the turn-level
   * display mode — a per-block toggle there is timing-dependent noise. */
  if (block.kind !== 'text' || !block.deliverable
      || !block.translatedMarkdown?.trim()) {
    details?.remove();
    return;
  }
  const alternative = block.displayMode === 'translated'
    ? block.markdown : block.translatedMarkdown;
  const alternativeMode = block.displayMode === 'translated'
    ? 'original' : 'translated';
  const document = node.ownerDocument;
  if (!details) {
    details = document.createElement('details');
    node.appendChild(details);
  }
  setStableClass(details, `bilingual-block bilingual-${alternativeMode}`);
  let summary = directClassChild<HTMLElement>(details, 'bilingual-header');
  if (!summary) {
    summary = document.createElement('summary');
    details.prepend(summary);
  }
  setStableClass(summary, 'bilingual-header');
  let label = directClassChild<HTMLElement>(summary, 'bilingual-label');
  if (!label) {
    label = document.createElement('span');
    summary.appendChild(label);
  }
  setStableClass(label, 'bilingual-label');
  setStableText(label, alternativeMode === 'original'
    ? textFor(ports, 'chat.bilingualOriginal', 'Original')
    : textFor(ports, 'chat.bilingualTranslated', 'Translation'));

  renderTranslationModel(summary, block.translationModel, ports, 'bilingual-model',
    alternativeMode === 'translated');
  let toggle = directClassChild<HTMLElement>(summary, 'bilingual-toggle');
  if (!toggle) {
    toggle = disclosureChevron(document, 'bilingual-toggle');
    summary.appendChild(toggle);
  } else if (!toggle.classList.contains('conversation-disclosure-chevron')) {
    const replacement = disclosureChevron(document, 'bilingual-toggle');
    toggle.replaceWith(replacement);
    toggle = replacement;
  }
  if (summary.lastElementChild !== toggle) summary.appendChild(toggle);
  let wrapper = directClassChild<HTMLElement>(details, 'bilingual-body');
  if (!wrapper) {
    wrapper = document.createElement('div');
    details.appendChild(wrapper);
  }
  setStableClass(wrapper, 'bilingual-body');
  let body = directClassChild<HTMLElement>(wrapper, 'md-content');
  if (!body) {
    body = document.createElement('div');
    wrapper.appendChild(body);
  }
  setStableClass(body, 'md-content');
  setManagedHtml(body, ports.renderSafeMarkdownHtml(alternative));
}
