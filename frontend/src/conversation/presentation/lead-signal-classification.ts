/**
 * Pure presentation helpers for Lead (Global Router, Project Lead, Watchdog)
 * conversations. Reads Rust-computed `projection.wakeEvent` and
 * `projection.controlOutcome` directly instead of regex-parsing protocol text.
 * DOM-free; never mutates Turn authority.
 */
import type { TurnControlOutcome, TurnWakeEvent } from '../../api/conversation-sync.generated';
import type { ConversationTurnViewModel } from './view-model/types';
import { coordinatorReportKind } from './view-model/report-placement';

export type LocalizeFn = (
  key: string,
  fallback: string,
  args?: Readonly<Record<string, string | number>>,
) => string;

export type InternalWakeKind = TurnWakeEvent['kind'];
export type InternalWakeTone = TurnWakeEvent['tone'];

export interface InternalWakePresentation {
  readonly kind: InternalWakeKind;
  readonly tone: InternalWakeTone;
  readonly labelKey: string;
  readonly labelFallback: string;
  readonly summary: string;
}

export interface StrippedControlTokens {
  readonly cleaned: string;
  readonly isSilent: boolean;
  readonly endTurnReason: string | null;
}

const END_TURN_RE = /(?:^|\n)[ \t]*\[END_TURN:\s*([a-z_]+)\][ \t]*(?=\n|$)|[ \t]*\[END_TURN:\s*([a-z_]+)\][ \t]*$/gi;
const BARE_SILENT_RE = /^\s*\[SILENT\]\s*$/i;

/** Strip machine turn-control markers (`[END_TURN: ...]` and bare `[SILENT]`).
 *  Prefers Rust-projected `controlOutcome` when available; falls back to the
 *  two-marker strip only for mid-stream deltas prior to Turn settlement. */
export function stripAssistantControlTokens(
  markdown: string,
  controlOutcome?: TurnControlOutcome | null,
): StrippedControlTokens {
  if (controlOutcome) {
    const cleaned = typeof controlOutcome.displayContent === 'string'
      ? controlOutcome.displayContent
      : (controlOutcome.silent ? '' : markdown);
    return {
      cleaned,
      isSilent: controlOutcome.silent === true,
      endTurnReason: controlOutcome.endTurnReason ?? null,
    };
  }
  if (!markdown) return { cleaned: '', isSilent: false, endTurnReason: null };
  let endTurnReason: string | null = null;
  const withoutEndTurn = markdown.replace(
    END_TURN_RE,
    (_match, g1: string | undefined, g2: string | undefined) => {
      const reason = (g1 || g2 || '').trim().toLowerCase();
      if (reason) endTurnReason = reason;
      return '';
    },
  ).trim();
  if (BARE_SILENT_RE.test(withoutEndTurn)) {
    return { cleaned: '', isSilent: true, endTurnReason };
  }
  return { cleaned: withoutEndTurn, isSilent: false, endTurnReason };
}

/** True when a coordinator turn was classified by Rust as an idle-wait no-op. */
export function isCoordinatorIdleWaitProse(
  _markdown: string,
  turn?: ConversationTurnViewModel,
): boolean {
  const projection = turn?.source?.projection;
  if (projection?.controlOutcome?.idleWait === true) return true;
  return projection?.translation?.skippedReason === 'coordinator_idle_wait';
}

const COORDINATOR_TOOL_LABELS: Readonly<Record<string, readonly [string, string]>> = {
  delegate_project_work: ['leadTool.delegateWork', 'Delegate task'],
  dispatch_project_assignment: ['leadTool.delegateWork', 'Delegate task'],
  review_project_work: ['leadTool.reviewWork', 'Review result'],
  update_task_progress: ['leadTool.updateBoard', 'Update progress'],
  poll: ['leadTool.pollWorkers', 'Check worker status'],
  await_project_workers: ['leadTool.awaitWorkers', 'Wait for workers'],
  get_project_workers: ['leadTool.listWorkers', 'Check active workers'],
  get_project_assignment: ['leadTool.inspectAssignment', 'Inspect task'],
  report_to_user: ['leadTool.sendReport', 'Send report'],
  finish_project_request: ['leadTool.finishRequest', 'Complete request'],
  cancel_project_work: ['leadTool.cancelWork', 'Cancel task'],
  request_user_decision: ['leadTool.askDecision', 'Request decision'],
  send_project_message: ['leadTool.sendProjectMessage', 'Message project'],
  get_project_messages: ['leadTool.readProjectMessages', 'Read project messages'],
  consider_project_message: ['leadTool.handleProjectMessage', 'Handle project message'],
  project_memory: ['leadTool.projectMemory', 'Project memory'],
  repair_project: ['leadTool.repairProject', 'Check workspace'],
  control_conversation: ['leadTool.controlSession', 'Control session'],
  get_conversation_status: ['leadTool.sessionStatus', 'Check session status'],
  route_to_project: ['leadTool.routeProject', 'Route to project lead'],
  list_projects: ['leadTool.listProjects', 'List projects'],
  inspect_runtime: ['leadTool.inspectRuntime', 'Inspect runtime health'],
};

/** Translate a known internal Coordinator/Router/Watchdog tool name into plain
 *  language; return null for ordinary coding/shell tools so they stay exact. */
export function humanizeCoordinatorToolName(
  toolName: string,
  localize: LocalizeFn,
): string | null {
  const clean = toolName.trim();
  const entry = Object.prototype.hasOwnProperty.call(COORDINATOR_TOOL_LABELS, clean)
    ? COORDINATOR_TOOL_LABELS[clean] : undefined;
  return entry ? localize(entry[0], entry[1]) : null;
}

/** Replace known Coordinator tool identifiers in a comma-separated tool list
 *  while leaving non-coordinator tool names verbatim. */
export function humanizeCoordinatorToolsList(
  toolsValue: string,
  localize: LocalizeFn,
): string {
  const items = toolsValue.split(',').map((item) => item.trim()).filter(Boolean);
  if (!items.length) return toolsValue;
  let changed = false;
  const seen = new Set<string>();
  const mapped: string[] = [];
  for (const item of items) {
    const friendly = humanizeCoordinatorToolName(item, localize);
    if (friendly) changed = true;
    const label = friendly ?? item;
    if (!seen.has(label)) {
      seen.add(label);
      mapped.push(label);
    }
  }
  return changed ? mapped.join(', ') : toolsValue;
}

/** Read Rust-projected `wakeEvent` directly. Never regex-parses protocol walls.
 *  Genuine human turns, verbatim Router forwards, and Autonomous Mode turns
 *  always return null. */
export function classifyInternalWakeTurn(
  turn: ConversationTurnViewModel | undefined,
  _fallbackText?: string,
): InternalWakePresentation | null {
  if (!turn) return null;
  const origin = turn.metadata?.origin;
  if (origin?.forwardedFrom) return null;
  if (turn.actor === 'virtual_user' && origin?.initiator === 'autopilot') return null;

  const wake = turn.source?.projection?.wakeEvent;
  if (wake && typeof wake.kind === 'string' && typeof wake.tone === 'string') {
    return {
      kind: wake.kind,
      tone: wake.tone,
      labelKey: wake.labelKey || 'conversation.wake.systemEvent',
      labelFallback: wake.labelFallback || 'System notice',
      summary: typeof wake.summary === 'string' ? wake.summary : '',
    };
  }
  // Structural fallback for synthetic virtual_user wakes lacking a server wakeEvent
  // (e.g. optimistic live turns prior to settlement or legacy transcripts).
  if (turn.actor === 'virtual_user') {
    const initiator = origin?.initiator;
    if (initiator === 'brain') {
      return {
        kind: 'machine_brief',
        tone: 'muted',
        labelKey: 'conversation.machineBrief.label',
        labelFallback: 'Automatic instruction',
        summary: '',
      };
    }
    if (initiator === 'proactive' || initiator === 'timer') {
      return {
        kind: 'watchdog_check',
        tone: 'muted',
        labelKey: 'conversation.wake.watchdogCheck',
        labelFallback: 'Scheduled check',
        summary: '',
      };
    }
    const raw = (typeof _fallbackText === 'string' && _fallbackText.trim())
      || (typeof turn.source?.projection?.content === 'string' ? turn.source.projection.content.trim() : '');
    if (raw) {
      if (raw.startsWith('[Worker Settlement Notice') || raw.startsWith('<worker_settlement')) {
        const failed = /\bstatus=(?:failed|failed_to_start)\b/i.test(raw);
        const cancelled = /\bstatus=cancelled\b/i.test(raw);
        const interrupted = /\bstatus=interrupted\b/i.test(raw);
        return {
          kind: 'worker_settlement',
          tone: failed ? 'danger' : interrupted ? 'warning' : cancelled ? 'muted' : 'success',
          labelKey: failed ? 'conversation.wake.workerFailed'
            : cancelled ? 'conversation.wake.workerCancelled'
            : interrupted ? 'conversation.wake.workerInterrupted'
            : 'conversation.wake.workerCompleted',
          labelFallback: failed ? 'Task failed'
            : cancelled ? 'Task cancelled'
            : interrupted ? 'Task interrupted'
            : 'Task completed',
          summary: '',
        };
      }
      if (raw.startsWith('[Conversation Watch Event')) {
        return {
          kind: 'watch_event',
          tone: 'info',
          labelKey: 'conversation.wake.watchEvent',
          labelFallback: 'Session update',
          summary: '',
        };
      }
      if (raw.startsWith('[Watchdog Notice') || raw.startsWith('[Watchdog fault signal')) {
        return {
          kind: 'watchdog_alert',
          tone: 'warning',
          labelKey: 'conversation.wake.watchdogAlert',
          labelFallback: 'Health alert',
          summary: '',
        };
      }
      if (raw.startsWith('[Project report relay') || raw.startsWith('[Coordinator report relay')) {
        return {
          kind: 'project_report',
          tone: 'info',
          labelKey: 'conversation.wake.projectReport',
          labelFallback: 'Project report',
          summary: '',
        };
      }
      if (initiator === 'peer' || initiator === 'swarm'
          || /^<(?:project_wake|settlement_envelope|coordinator_wake|system_event)\b/i.test(raw)) {
        return {
          kind: 'system_event',
          tone: 'muted',
          labelKey: 'conversation.wake.systemEvent',
          labelFallback: 'System notice',
          summary: '',
        };
      }
    }
  }
  return null;
}

/** True when a settled assistant turn completed silently in the background
 *  (no owner-facing prose, reports, plans, files or terminal errors). */
export function isSilentBackgroundTurn(
  turn: ConversationTurnViewModel | undefined,
): boolean {
  if (!turn || turn.actor !== 'assistant' || turn.status !== 'completed') return false;
  if (turn.commandPending || turn.metadata?.waitingOn) return false;
  if (coordinatorReportKind(turn.kind)) return false;
  const blocks = turn.blocks ?? [];
  const hasVisibleOutput = blocks.some((block) => (
    (block.kind === 'text' && Boolean((block.displayMarkdown ?? block.markdown).trim()))
    || block.kind === 'coordinator-report'
    || block.kind === 'proposed-plan'
    || block.kind === 'plan-execution'
    || block.kind === 'file-changes'
    || block.kind === 'image-generation'
    || block.kind === 'autopilot-run-notice'
    || block.kind === 'live-status'
    || (block.kind === 'activity-event' && Boolean(block.terminalError))
  ));
  if (hasVisibleOutput) return false;

  if (turn.source?.projection?.controlOutcome?.silent === true) return true;
  const settlement = turn.source?.settlement as { silent?: boolean } | undefined;
  if (settlement?.silent === true) return true;

  const isCoordinator = (turn.source?.conversationId || '').startsWith('coordinator-');
  const hasTools = blocks.some((block) => block.kind === 'tool' || block.kind === 'program');
  return isCoordinator && hasTools;
}

/** Plain-language one-line summary for a settled silent background turn. */
export function summarizeSilentBackgroundTurn(
  turn: ConversationTurnViewModel,
  localize: LocalizeFn,
): string {
  const actions: string[] = [];
  const seen = new Set<string>();
  for (const block of turn.blocks) {
    if (block.kind !== 'tool') continue;
    const label = humanizeCoordinatorToolName(block.name, localize) ?? block.name;
    if (label && !seen.has(label)) {
      seen.add(label);
      actions.push(label);
    }
  }
  if (!actions.length) {
    return localize(
      'conversation.silentActivity.summary',
      'Handled in background (no action needed)',
    );
  }
  return localize(
    'conversation.silentActivity.withTools',
    'Handled in background · {actions}',
    { actions: actions.join(' · ') },
  );
}
