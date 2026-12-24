/** Pure presentation over the backend-authored live phase in TurnState. */

type UnknownRecord = Record<string, unknown>;

export interface ConversationRateLimitPresentation {
  model: string;
  attempt: number;
}

export interface ConfiguredFallbackTarget {
  model: string;
  providerId?: string;
  providerName?: string;
}

export interface ExplicitFallbackPhaseOffer extends ConfiguredFallbackTarget {
  conversationId: string;
  turnId: string;
  attemptId: string;
  projectionRevision: number;
  currentModel: string;
  currentProviderId?: string;
}

/** The live phase is an offer hint; the click path revalidates its exact Turn
 * and resolves this same catalog row through the existing model route picker. */
export function configuredFallbackPhaseOffer(
  phase: unknown,
  turn: {
    conversationId?: unknown;
    turnId?: unknown;
    currentAttemptId?: unknown;
    status?: unknown;
    laneId?: unknown;
    actor?: unknown;
    kind?: unknown;
    projectionRevision?: unknown;
    projection?: unknown;
    transientPresentation?: unknown;
  } | null | undefined,
  target: ConfiguredFallbackTarget | null | undefined,
  fallbackDisabled = false,
): ExplicitFallbackPhaseOffer | null {
  if (!phase || typeof phase !== 'object' || Array.isArray(phase)
      || !turn || turn.transientPresentation
      || !presentConversationRateLimit(phase)) return null;
  const value = phase as UnknownRecord;
  const currentModel = typeof value.model === 'string' ? value.model.trim() : '';
  const currentAttemptId = typeof turn.currentAttemptId === 'string'
    ? turn.currentAttemptId : '';
  const targetModel = typeof target?.model === 'string' ? target.model.trim() : '';
  if (value.dispatchMode !== 'strict_model' || fallbackDisabled || !currentModel
      || !currentAttemptId || !targetModel || targetModel === currentModel
      || (turn.status !== 'running' && turn.status !== 'pending')
      || typeof turn.conversationId !== 'string' || !turn.conversationId
      || typeof turn.turnId !== 'string' || !turn.turnId
      || turn.laneId !== 'main' || turn.actor !== 'assistant'
      || (turn.kind !== 'reply' && turn.kind !== 'text')) return null;
  const projection = turn.projection && typeof turn.projection === 'object'
      && !Array.isArray(turn.projection)
    ? turn.projection as UnknownRecord : {};
  const origin = projection.origin && typeof projection.origin === 'object'
      && !Array.isArray(projection.origin)
    ? projection.origin as UnknownRecord : {};
  const initiator = typeof origin.initiator === 'string' ? origin.initiator : '';
  if (initiator && initiator !== 'human') return null;
  if (projection.orchestration || projection._projectDispatchAdmission
      || projection.flowDefinition || projection.flowBuiltin || projection.flowId
      || projection.autopilot || projection.delegateMode) return null;
  const projectionRevision = Number(turn.projectionRevision);
  return {
    conversationId: String(turn.conversationId || ''),
    turnId: String(turn.turnId || ''),
    attemptId: currentAttemptId,
    projectionRevision: Number.isInteger(projectionRevision) && projectionRevision >= 0
      ? projectionRevision : 0,
    currentModel,
    ...(typeof value.providerId === 'string' && value.providerId
      ? { currentProviderId: value.providerId } : {}),
    model: targetModel,
    ...(target?.providerId ? { providerId: target.providerId } : {}),
    ...(target?.providerName ? { providerName: target.providerName } : {}),
  };
}

/** Return sidebar-visible rate-limit detail, or null for every other wait. */
export function presentConversationRateLimit(
  phase: unknown,
): ConversationRateLimitPresentation | null {
  if (!phase || typeof phase !== 'object' || Array.isArray(phase)) return null;
  const value = phase as UnknownRecord;
  if (value.phase !== 'retrying') return null;
  const detailArgs = value.detailArgs && typeof value.detailArgs === 'object'
      && !Array.isArray(value.detailArgs)
    ? value.detailArgs as UnknownRecord : {};
  // Subscription/billing quota exhaustion is NOT a transient rate limit: it
  // won't recover in seconds, so it must not light the "限流中/rate-limited"
  // chip. It renders through its own detailKey/reasonKey copy instead.
  const quotaExhausted = value.detailKey === 'stream.phase.subscriptionQuotaReached'
    || value.detailKey === 'stream.phase.waitingQuotaRecovery'
    || value.detailKey === 'stream.phase.waitingQuotaReset'
    || value.detailKey === 'stream.phase.waitingQuotaResetAction'
    || detailArgs.reasonKey === 'stream.retryReason.subscriptionQuotaReached';
  if (quotaExhausted
      || detailArgs.reasonKey === 'stream.retryReason.keyBalanceExhausted') return null;
  const rateLimited = value.detailKey === 'stream.phase.retryRateLimited'
    || detailArgs.reasonKey === 'stream.retryReason.waitingForModel'
    || detailArgs.reasonKey === 'stream.retryReason.rateLimited';
  if (!rateLimited) return null;
  const attempt = Number(value.attempt || 0);
  return {
    model: typeof detailArgs.model === 'string' ? detailArgs.model : '',
    attempt: Number.isFinite(attempt) ? attempt : 0,
  };
}

import type { TransientTurnPresentation } from '../domain/transient-turn';
import {
  humanizeCoordinatorToolName,
  humanizeCoordinatorToolsList,
} from './lead-signal-classification';

export type LivePhaseText = (
  key: string, fallback: string, args?: Readonly<Record<string, string | number>>,
) => string;

function formatSupplyWaitCountdown(
  wakeAtMs?: number,
  waitMs?: number,
  nowMs = Date.now(),
): string | null {
  let remSec = 0;
  if (typeof wakeAtMs === 'number' && Number.isFinite(wakeAtMs) && wakeAtMs > 0) {
    remSec = Math.max(0, Math.ceil((wakeAtMs - nowMs) / 1000));
  } else if (typeof waitMs === 'number' && Number.isFinite(waitMs) && waitMs > 0) {
    remSec = Math.max(1, Math.ceil(waitMs / 1000));
  }
  if (remSec <= 0) return null;
  if (remSec >= 3600) {
    const hours = Math.floor(remSec / 3600);
    const mins = Math.floor((remSec % 3600) / 60);
    return mins > 0 ? `${hours}h ${mins}m` : `${hours}h`;
  }
  if (remSec >= 60) {
    const mins = Math.floor(remSec / 60);
    const secs = remSec % 60;
    return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
  }
  return `${remSec}s`;
}

/** One label policy for normal attempts, virtual users and Goal root summaries.
 * Caller owns DOM and Goal role context; storage warnings always stay local. */
export function presentLivePhaseLabel(
  value: TransientTurnPresentation,
  text: LivePhaseText,
  nowMs = Date.now(),
): string {
  const phase = value.phase || 'working';
  if (phase === 'storage_wedged') {
    return text('stream.phase.storageWedged',
      'Execution records could not be saved. Status updates are paused while the server retries.');
  }
  const phaseFallback = phase === 'executor_preparing'
    ? 'Message received, getting ready…'
    : phase === 'executor_queued'
      ? 'Queued for processing…'
      : phase === 'worker_starting' ? 'Preparing context…' : '';
  const localizedDetailArgs = (() => {
    const rawArgs = value.detailArgs;
    if (!rawArgs) return rawArgs;
    if (value.detailKey === 'stream.phase.runningTools' && typeof rawArgs.tools === 'string') {
      const friendly = humanizeCoordinatorToolsList(rawArgs.tools, text);
      if (friendly !== rawArgs.tools) return { ...rawArgs, tools: friendly };
    }
    if ((value.detailKey === 'stream.phase.preparingToolCall'
        || value.detailKey === 'stream.phase.runningToolIntent')
        && typeof rawArgs.tool === 'string') {
      const friendly = humanizeCoordinatorToolName(rawArgs.tool, text);
      if (friendly) return { ...rawArgs, tool: friendly };
    }
    return rawArgs;
  })();
  const localizedDetail = value.detailKey
    ? text(value.detailKey, value.detail || value.label || phaseFallback, localizedDetailArgs) : '';
  let label = localizedDetail || value.detail || value.label;
  if (phase === 'warming') label = text('autopilot.warming', 'Autonomous mode is starting…');
  else if (phase === 'thinking_active') label = text('stream.thinking.active', 'Thinking…');
  else if (phase === 'llm_thinking' && !label) label = text('stream.phase.generatingResponse', 'Generating response…');
  else if (phase === 'tool_exec' && value.tools?.length && !localizedDetail) {
    label = value.detail || value.tools.map((tool) => humanizeCoordinatorToolName(tool, text) ?? tool).join(', ');
  }
  else if (phase === 'retrying' && !localizedDetail && !value.detail) label = text('stream.phase.retrying', 'Retrying…');
  else if (phase === 'waiting' && !localizedDetail && !value.detail) label = text('stream.phase.waitingWorkerStatus', 'Working on your request…');
  else if (phase === 'responding' && !value.detail) label = text('stream.phase.generatingResponse', 'Generating response…');
  if (phase === 'retrying' && typeof value.wakeAtMs === 'number' && value.wakeAtMs > 0) {
    const countdown = formatSupplyWaitCountdown(value.wakeAtMs, value.waitMs, nowMs);
    if (countdown && label && !label.includes(`(${countdown})`)) {
      label = `${label} (${countdown})`;
    }
  }
  if (!label && phase === 'waiting_model') {
    label = value.model
      ? text('stream.phase.waitingForModel', 'Waiting for {model} to start replying…', { model: value.model })
      : text('stream.phase.waitingModel', 'Waiting for the model to start replying…');
  }
  const route = value.modelRoute;
  if (route?.selectedModel && route.resolvedModel && route.selectedModel !== route.resolvedModel
      && value.detailKey !== 'stream.phase.modelRouted') {
    const routeLabel = text('stream.phase.modelRouted', 'Model routing: {from} → {to} ({role}, {tier})', {
      from: route.selectedModel, to: route.resolvedModel, role: route.role, tier: route.tier,
    });
    label = label ? `${routeLabel} · ${label}` : routeLabel;
  }
  return label;
}

export interface CompactLiveActivity {
  label: string;
  title: string;
}

function clipCompact(text: string, maxChars: number): string {
  const clean = text.replace(/\s+/g, ' ').trim();
  if (clean.length <= maxChars) return clean;
  return `${clean.slice(0, Math.max(1, maxChars - 1))}…`;
}

/** Compact sidebar-friendly live activity summary from backend-authored livePhase,
 * so Leads and Workers show what tool/phase/model they are actually running
 * instead of an opaque static "Answering" badge. */
export function presentCompactLiveActivity(
  phase: unknown,
  nowMs = Date.now(),
): CompactLiveActivity | null {
  if (!phase || typeof phase !== 'object' || Array.isArray(phase)) return null;
  const value = phase as UnknownRecord;
  const phaseName = typeof value.phase === 'string' ? value.phase.trim() : '';
  const tools = Array.isArray(value.tools)
    ? value.tools.filter((item): item is string => typeof item === 'string' && item.trim().length > 0).map(s => s.trim())
    : [];
  const detail = typeof value.detail === 'string' ? value.detail.trim() : '';
  const rawLabel = typeof value.label === 'string' ? value.label.trim() : '';
  const model = typeof value.model === 'string' ? value.model.trim() : '';
  const attempt = Number(value.attempt || 0);
  const wakeAtMs = typeof value.wakeAtMs === 'number' ? value.wakeAtMs : undefined;
  const waitMs = typeof value.waitMs === 'number' ? value.waitMs : undefined;
  const waitCountdown = phaseName === 'retrying'
    ? formatSupplyWaitCountdown(wakeAtMs, waitMs, nowMs)
    : null;

  let label = '';
  if (tools.length > 0) {
    label = tools.length > 1
      ? `${clipCompact(tools[0], 18)} +${tools.length - 1}`
      : clipCompact(tools[0], 24);
  } else if (phaseName === 'storage_wedged') {
    label = 'Storage retry';
  } else if (phaseName === 'retrying') {
    if (Number.isFinite(attempt) && attempt > 0) {
      label = `Retry #${attempt}`;
    } else if (waitCountdown) {
      label = model ? `Wait ${waitCountdown} · ${clipCompact(model, 12)}` : `Wait ${waitCountdown}`;
    } else {
      label = clipCompact(detail || rawLabel || 'Retrying', 24);
    }
  } else if (phaseName === 'waiting_model') {
    label = model ? clipCompact(model, 22) : clipCompact(detail || rawLabel, 24);
  } else if (phaseName === 'thinking_active' || phaseName === 'llm_thinking') {
    label = model ? `Thinking · ${clipCompact(model, 14)}` : 'Thinking';
  } else if (detail || rawLabel) {
    label = clipCompact(detail || rawLabel, 24);
  }
  if (!label) return null;

  const titleParts: string[] = [];
  if (tools.length > 0) titleParts.push(tools.join(', '));
  if (detail && detail !== tools.join(', ')) titleParts.push(detail);
  else if (!tools.length && rawLabel) titleParts.push(rawLabel);
  if (model) titleParts.push(model);
  if (waitCountdown) titleParts.push(waitCountdown);
  if (phaseName === 'retrying' && Number.isFinite(attempt) && attempt > 0) {
    titleParts.push(`#${attempt}`);
  }
  const title = titleParts.join(' · ') || label;
  return { label, title };
}

/** Choose a joined Goal worker phase only for a waiting root, not warnings. */
export function liveStatusPhase(value: TransientTurnPresentation): TransientTurnPresentation {
  return value.goalProgress?.rootSummary && value.phase === 'waiting'
    ? value.goalProgress.currentPhase ?? value : value;
}
