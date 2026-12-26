/**
 * Live-status DOM projection, elapsed wait ticker and visibility-scoped
 * animation guard. Zero module-scope listeners or timers; the tick lifecycle
 * starts only when a live-status block renders and retires with its last node.
 * Entry points: renderLiveStatusBlock, disposeLiveStatusAnimation.
 * Dependencies: conversation-view-model, transient-turn, ports, stable-dom,
 * localized-copy, live-phase, swarm-launch-summary, button, visible-animation.
 */
import {
  type ConversationBlockViewModel,
  type ConversationTurnViewModel,
} from '../../presentation/conversation-view-model';
import type { TransientTurnPresentation } from '../../domain/transient-turn';
import type { ClassicConversationRendererPorts } from './ports';
import { setStableAttribute } from './stable-dom';
import { formatDuration, textFor } from './localized-copy';
import {
  configuredFallbackPhaseOffer,
  liveStatusPhase,
  presentLivePhaseLabel,
} from '../../presentation/live-phase';
import { swarmAgentPhaseLabel } from '../../presentation/swarm-launch-summary';
import { createButton } from '../../../ui/button';
import { observeVisibleAnimation } from '../../../ui/visible-animation';
import { isDocumentEffectivelyHidden } from '../../../core/native-bridge';

const liveStatusAnimCleanups = new WeakMap<HTMLElement, () => void>();

function setStableClass(node: HTMLElement, className: string): void {
  if (node.className !== className) node.className = className;
}

function attachLiveAnimationGuard(host: HTMLElement, target: HTMLElement): void {
  liveStatusAnimCleanups.get(host)?.();
  liveStatusAnimCleanups.set(host, observeVisibleAnimation(target));
}

/* Client-side tick for the sparse wait phases. The backend only ships a new
 * elapsed frame on power-of-two heartbeats (RetryPhaseEventBudget), so the
 * visible counter would otherwise freeze between server frames. We re-anchor
 * on every real render and advance the number locally once per second. This
 * costs no network/server work: it only rewrites one text node in place. */
interface WaitTickState {
  /** Server-reported elapsed seconds at anchor time. */
  anchor: number;
  /** Client clock (ms) when the anchor frame was rendered. */
  at: number;
  prefix: string;
  suffix: string;
}
const waitTickStates = new WeakMap<HTMLElement, WaitTickState>();
/* Live-status node -> backend epoch-ms start of the call it reports. */
const elapsedTickStates = new WeakMap<HTMLElement, number>();
let waitTickTimer: ReturnType<typeof setInterval> | null = null;
let waitTickDoc: Document | null = null;
let waitTickWatchCleanup: (() => void) | null = null;
let waitTickObservingWorkspace = false;

export function disposeLiveStatusAnimation(node: HTMLElement): void {
  const cleanup = liveStatusAnimCleanups.get(node);
  if (cleanup) {
    liveStatusAnimCleanups.delete(node);
    cleanup();
  }
  const waiting = waitTickStates.delete(node);
  const timing = elapsedTickStates.delete(node);
  if ((waiting || timing) && waitTickDoc && !hasTrackedWaitTickNodes(waitTickDoc)) {
    teardownWaitTick();
  }
}

function isWaitTickDocumentHidden(doc: Document): boolean {
  return isDocumentEffectivelyHidden(doc);
}

function isWaitTickChatColumnHidden(doc: Document): boolean {
  const ws = doc.body?.dataset?.workspace;
  if (ws === 'world') return doc.body?.dataset?.conversationDock !== 'chat';
  if (ws && ws !== 'chat') return true;
  return !ws && doc.documentElement?.dataset?.landing === 'world';
}

function isWaitTickPaused(doc: Document, canObserveWorkspace: boolean): boolean {
  return isWaitTickDocumentHidden(doc)
    || (canObserveWorkspace && isWaitTickChatColumnHidden(doc));
}

function hasTrackedWaitTickNodes(doc: Document): boolean {
  const nodes = doc.querySelectorAll<HTMLElement>('.conversation-block--live-status');
  for (const node of Array.from(nodes)) {
    if (elapsedTickStates.has(node) && node.querySelector('.stream-phase-elapsed')) return true;
    if (waitTickStates.has(node) && node.querySelector('.stream-phase-text')) return true;
  }
  return false;
}

function stopWaitTickInterval(): void {
  if (waitTickTimer != null) {
    clearInterval(waitTickTimer);
    waitTickTimer = null;
  }
}

function teardownWaitTick(): void {
  stopWaitTickInterval();
  const cleanup = waitTickWatchCleanup;
  waitTickWatchCleanup = null;
  waitTickDoc = null;
  waitTickObservingWorkspace = false;
  cleanup?.();
}

function elapsedSince(startedAt: number): string {
  return formatDuration((Date.now() - startedAt) / 1000);
}

function waitTickEligible(block: Extract<ConversationBlockViewModel, { kind: 'live-status' }>): boolean {
  const value = block.value;
  const providerWait = value.phase === 'waiting_model'
    && (value.detailKey === 'stream.phase.waitingForResponse'
      || value.detailKey === 'stream.phase.waitingForProviderResponse'
      || value.detailKey === 'stream.phase.waitingQuotaReset'
      || value.detailKey === 'stream.phase.waitingQuotaResetAction'
      || value.detailKey === 'stream.phase.streamStalled');
  const toolCallGeneration = value.phase === 'llm_thinking'
    && value.detailKey === 'stream.phase.preparingToolCall';
  return (providerWait || toolCallGeneration)
    && typeof value.detailArgs?.elapsed === 'number'
    && Number.isFinite(value.detailArgs.elapsed);
}

/* Stands in for the elapsed argument while locating it in the composed label:
 * locales that place {model} or {tool} first would otherwise let a digit in
 * that name be ticked instead of the counter. */
const ELAPSED_MARKER = '\uE000';

function tickWaitNodes(doc: Document): boolean {
  /* The WeakMap is not iterable; scan live nodes each second. There is at
   * most one live-status block per active turn, so this stays trivial. */
  const nodes = doc.querySelectorAll<HTMLElement>('.conversation-block--live-status');
  if (nodes.length === 0) return false;
  let anyActiveTick = false;
  for (const node of Array.from(nodes)) {
    const startedAt = elapsedTickStates.get(node);
    const clock = startedAt == null ? null : node.querySelector<HTMLElement>('.stream-phase-elapsed');
    if (clock && startedAt != null) {
      anyActiveTick = true;
      const elapsed = elapsedSince(startedAt);
      if (clock.textContent !== elapsed) clock.textContent = elapsed;
    }
    const state = waitTickStates.get(node);
    if (!state) continue;
    const target = node.querySelector<HTMLElement>('.stream-phase-text');
    if (!target) continue;
    anyActiveTick = true;
    const elapsed = state.anchor + Math.floor((Date.now() - state.at) / 1000);
    const next = state.prefix + elapsed + state.suffix;
    if (target.textContent !== next) target.textContent = next;
  }
  return anyActiveTick;
}

function startWaitTickInterval(): void {
  if (waitTickTimer != null) return;
  waitTickTimer = setInterval(syncWaitTick, 1000);
  /* Do not keep the event loop alive just for the tick (browser no-op). */
  (waitTickTimer as unknown as { unref?: () => void }).unref?.();
}

function syncWaitTick(): void {
  const doc = waitTickDoc;
  if (!doc) {
    teardownWaitTick();
    return;
  }
  if (isWaitTickPaused(doc, waitTickObservingWorkspace)) {
    stopWaitTickInterval();
    if (!hasTrackedWaitTickNodes(doc)) teardownWaitTick();
    return;
  }
  if (!tickWaitNodes(doc)) {
    teardownWaitTick();
    return;
  }
  startWaitTickInterval();
}

function ensureWaitTickWatcher(doc: Document): void {
  if (waitTickWatchCleanup) return;
  const view = doc.defaultView;
  const onVisibility = (): void => { syncWaitTick(); };
  const onPageHide = (event: PageTransitionEvent): void => {
    if (!event.persisted) teardownWaitTick();
  };
  doc.addEventListener('visibilitychange', onVisibility);
  view?.addEventListener('pagehide', onPageHide);
  const ObserverCtor = view?.MutationObserver
    ?? (typeof MutationObserver === 'function' ? MutationObserver : undefined);
  let observer: MutationObserver | null = null;
  if (typeof ObserverCtor === 'function') {
    observer = new ObserverCtor(onVisibility);
    if (doc.body) {
      observer.observe(doc.body, {
        attributes: true,
        attributeFilter: ['data-workspace', 'data-conversation-dock'],
      });
    }
    if (doc.documentElement) {
      observer.observe(doc.documentElement, {
        attributes: true,
        attributeFilter: ['data-landing'],
      });
    }
  }
  waitTickObservingWorkspace = observer !== null;
  waitTickWatchCleanup = () => {
    doc.removeEventListener('visibilitychange', onVisibility);
    view?.removeEventListener('pagehide', onPageHide);
    observer?.disconnect();
    waitTickObservingWorkspace = false;
  };
}

function ensureWaitTickTimer(doc: Document): void {
  if (waitTickDoc && waitTickDoc !== doc) teardownWaitTick();
  waitTickDoc = doc;
  ensureWaitTickWatcher(doc);
  if (isWaitTickPaused(doc, waitTickObservingWorkspace)) {
    stopWaitTickInterval();
    return;
  }
  startWaitTickInterval();
}

export function renderLiveStatusBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'live-status' }>,
  ports: ClassicConversationRendererPorts,
  turn?: ConversationTurnViewModel,
): void {
  const value = block.value;
  setStableClass(node, 'conversation-block conversation-block--live-status');
  setStableAttribute(node, 'role', 'status');
  setStableAttribute(node, 'aria-live', 'polite');
  setStableAttribute(node, 'aria-atomic', 'true');
  const document = node.ownerDocument;
  const phase = value.phase || 'working';
  const goal = value.goalProgress;
  const composeLabel = (status: TransientTurnPresentation): string => {
    const label = presentLivePhaseLabel(liveStatusPhase(status),
      (key, fallback, args) => textFor(ports, key, fallback, args));
    if (!goal || phase === 'storage_wedged') return label;
    const roleKeys: Record<string, [string, string]> = {
      worker: ['stream.goal.role.worker', 'Worker'],
      planner: ['stream.goal.role.planner', 'Planner'],
      critic: ['stream.goal.role.critic', 'Critic'],
      virtual_user: ['stream.goal.role.virtualUser', 'Virtual user'],
    };
    const [key, fallback] = roleKeys[goal.role] ?? ['', goal.role];
    const role = textFor(ports, key, fallback);
    const context = textFor(ports,
      goal.rootSummary ? 'stream.goal.activeRoot' : 'stream.goal.activePhase',
      goal.rootSummary ? 'Run ongoing · Iteration {iteration} · {role}' : 'Iteration {iteration} · {role}',
      { iteration: goal.iteration, role });
    const workers = goal.workers.map(worker =>
      worker.text + ' · ' + swarmAgentPhaseLabel(worker,
        (key, fallback, args) => textFor(ports, key, fallback, args))
      + (worker.latestTool ? ' · ' + textFor(ports, 'stream.goal.latestTool',
        'Latest tool: {tool}', { tool: worker.latestTool }) : '')
      + (worker.toolError ? ' · ' + textFor(ports,
        'stream.goal.toolError', 'Latest tool error: {error}', { error: worker.toolError }) : '')
    ).join('; ');
    return `${context}${label ? ' · ' + label : ''}${workers ? ' · ' + workers : ''}`;
  };
  const label = composeLabel(value);
  if (phase === 'warming') {
    const status = document.createElement('div');
    status.className = 'stream-status';
    const pulse = document.createElement('div');
    pulse.className = 'pulse';
    status.append(pulse, label);
    node.replaceChildren(status);
    attachLiveAnimationGuard(node, status);
    return;
  }

  const row = document.createElement('div');
  row.className = `stream-phase${
    phase === 'retrying' ? ' stream-phase-retrying' : ''}${
    phase === 'storage_wedged' ? ' stream-phase-wedged' : ''}${
    phase === 'thinking_active' ? ' stream-phase-thinking' : ''}`;
  const textNode = document.createElement('span');
  textNode.className = 'stream-phase-text';
  textNode.textContent = label;
  if (waitTickEligible(block)) {
    const elapsed = Number(value.detailArgs!.elapsed);
    const marked = composeLabel({
      ...value, detailArgs: { ...value.detailArgs, elapsed: ELAPSED_MARKER },
    });
    const at = marked.indexOf(ELAPSED_MARKER);
    if (at >= 0) {
      waitTickStates.set(node, {
        anchor: elapsed,
        at: Date.now(),
        prefix: marked.slice(0, at),
        suffix: marked.slice(at + ELAPSED_MARKER.length),
      });
      ensureWaitTickTimer(document);
    } else {
      waitTickStates.delete(node);
    }
  } else {
    waitTickStates.delete(node);
  }
  if (phase === 'thinking_active' && value.thinkingLength != null) {
    const counter = document.createElement('span');
    counter.className = 'stream-phase-counter';
    counter.textContent = textFor(
      ports, 'stream.phase.chars', `${value.thinkingLength} chars`,
      { n: value.thinkingLength },
    );
    textNode.appendChild(counter);
  }
  const startedAt = value.startedAt;
  if (startedAt != null) {
    const clock = document.createElement('span');
    clock.className = 'stream-phase-ctx stream-phase-elapsed';
    /* A per-second rewrite inside the polite live region would be announced
     * every second; the phase text carries the announcement. */
    clock.setAttribute('aria-hidden', 'true');
    clock.textContent = elapsedSince(startedAt);
    textNode.appendChild(clock);
    elapsedTickStates.set(node, startedAt);
    ensureWaitTickTimer(document);
  } else {
    elapsedTickStates.delete(node);
  }
  if (waitTickDoc === document && !waitTickStates.has(node) && !elapsedTickStates.has(node)
      && !hasTrackedWaitTickNodes(document)) {
    teardownWaitTick();
  }
  const dots = document.createElement('span');
  dots.className = 'stream-phase-dots';
  dots.append(
    document.createElement('span'),
    document.createElement('span'),
    document.createElement('span'),
  );
  for (const dot of Array.from(dots.children)) dot.textContent = '.';
  row.append(textNode, dots);
  const offer = configuredFallbackPhaseOffer(
    block.source, turn?.source,
    ports.configuredFallbackTarget?.(turn?.source.conversationId || ''),
  );
  if (offer) {
    const from = offer.currentProviderId
      ? `${offer.currentModel} (${offer.currentProviderId})` : offer.currentModel;
    const to = offer.providerName
      ? `${offer.model} (${offer.providerName})` : offer.model;
    const action = createButton({
      label: textFor(ports, 'stream.useConfiguredFallback',
        'Stop and use fallback {model}', { model: to }),
      title: textFor(ports, 'stream.useConfiguredFallbackHint',
        'Stop {from} and start one explicit recovery attempt with {to}', { from, to }),
      variant: 'secondary', size: 'sm', wrap: true,
    }, document);
    action.dataset.conversationAction = 'use-configured-fallback';
    action.classList.add('stream-use-fallback');
    row.append(action);
  } else if (turn && turn.status !== 'running' && turn.status !== 'pending') {
    const retry = ports.explicitFallbackRetry?.(
      turn.source.conversationId, turn.turnId,
    );
    if (retry) {
      const action = createButton({
        label: textFor(ports, 'stream.retryConfiguredFallback',
          'Retry fallback recovery with {model}', { model: retry.model }),
        title: textFor(ports, 'stream.retryConfiguredFallbackHint',
          'Replay the same fallback command; do not stop or create a different Attempt'),
        variant: 'secondary', size: 'sm', wrap: true,
      }, document);
      action.dataset.conversationAction = 'retry-configured-fallback';
      action.classList.add('stream-use-fallback');
      row.append(action);
    }
  }
  node.replaceChildren(row);
  attachLiveAnimationGuard(node, row);
}
