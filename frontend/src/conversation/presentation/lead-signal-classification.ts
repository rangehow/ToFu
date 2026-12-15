/**
 * Pure presentation classification for Lead (Global Router, Project Lead,
 * Watchdog) conversations: strips machine turn-control tokens, classifies
 * internal coordination wake payloads into compact semantic cards, summarizes
 * silent background turns, and maps internal Coordinator tool names to plain
 * language. DOM-free; never mutates Turn authority.
 * Entry points: stripAssistantControlTokens, isCoordinatorIdleWaitProse,
 * classifyInternalWakeTurn, isSilentBackgroundTurn,
 * summarizeSilentBackgroundTurn, humanizeCoordinatorToolName,
 * humanizeCoordinatorToolsList.
 * Dependencies: view-model/types, view-model/report-placement.
 */
import type { ConversationTurnViewModel } from './view-model/types';
import { coordinatorReportKind } from './view-model/report-placement';

export type LocalizeFn = (
  key: string,
  fallback: string,
  args?: Readonly<Record<string, string | number>>,
) => string;

export type InternalWakeKind =
  | 'worker_settlement'
  | 'project_report'
  | 'project_question'
  | 'project_message'
  | 'watchdog_alert'
  | 'watchdog_resume'
  | 'watchdog_check'
  | 'watch_event'
  | 'system_event'
  | 'machine_brief';

export type InternalWakeTone = 'success' | 'warning' | 'danger' | 'info' | 'muted';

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
const LEGACY_IDLE_WAIT_RE = /^(?:No action taken(?:,\s*nothing pending)?|Nothing pending)\.?$/i;

/** Strip machine turn-control markers (`[END_TURN: ...]` and bare `[SILENT]`)
 *  from assistant prose for display without mutating stored Turn authority. */
export function stripAssistantControlTokens(markdown: string): StrippedControlTokens {
  if (!markdown) return { cleaned: '', isSilent: false, endTurnReason: null };
  let endTurnReason: string | null = null;
  const withoutEndTurn = markdown.replace(END_TURN_RE, (_match, g1: string | undefined, g2: string | undefined) => {
    const reason = (g1 || g2 || '').trim().toLowerCase();
    if (reason) endTurnReason = reason;
    return '';
  }).trim();
  if (BARE_SILENT_RE.test(withoutEndTurn)) {
    return { cleaned: '', isSilent: true, endTurnReason };
  }
  return { cleaned: withoutEndTurn, isSilent: false, endTurnReason };
}

/** Recognize both current (`skippedReason === 'coordinator_idle_wait'`) and
 *  historical coordinator no-op prose so idle checks read as a quiet line
 *  instead of a boxed reply with a "Reply" rubric. */
export function isCoordinatorIdleWaitProse(
  markdown: string,
  turn?: ConversationTurnViewModel,
): boolean {
  if (turn?.source?.projection?.translation?.skippedReason === 'coordinator_idle_wait') {
    return true;
  }
  if (!turn || turn.actor !== 'assistant') return false;
  const convId = turn.source?.conversationId || '';
  if (!convId.startsWith('coordinator-')) return false;
  const { cleaned } = stripAssistantControlTokens(markdown);
  return Boolean(cleaned) && LEGACY_IDLE_WAIT_RE.test(cleaned);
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

function rawTurnInputText(turn: ConversationTurnViewModel): string {
  const content = turn.source?.projection?.content;
  if (typeof content === 'string' && content.trim()) {
    return content;
  }
  const textBlock = (turn.blocks ?? []).find((block) => block.kind === 'text');
  return textBlock?.kind === 'text' ? (textBlock.displayMarkdown ?? textBlock.markdown) : '';
}

function cleanLine(line: string): string {
  return line
    .replace(/^[#>*\-\s]+/, '')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .trim();
}

function firstMeaningfulLine(markdown: string, skipHeader = false): string {
  const lines = markdown.split('\n');
  let skippedFirst = false;
  for (const raw of lines) {
    const text = cleanLine(raw);
    if (!text) continue;
    if (skipHeader && !skippedFirst && /^\[[^\]]+\]/.test(text)) {
      skippedFirst = true;
      continue;
    }
    if (/^(?:Details|Payload|Raw|Metadata)\s*:\s*[{[]/i.test(text)) continue;
    if (/^Do not call report_to_user\b/i.test(text)) continue;
    if (/^Inspect\s+(?:the\s+)?(?:assignment|conversation|watch)\b/i.test(text)) continue;
    return text;
  }
  for (const raw of lines) {
    const text = cleanLine(raw);
    if (text) return text;
  }
  return '';
}

function fieldValue(text: string, names: ReadonlyArray<string>): string {
  for (const name of names) {
    const re = new RegExp(`(?:^|\\n)[ \\t]*(?:[-*]\\s*)?(?:\\*\\*)?${name}(?:\\*\\*)?\\s*[:=]\\s*([^\\n]+)`, 'i');
    const match = re.exec(text);
    if (match?.[1]) {
      const value = cleanLine(match[1]);
      if (value && !/^[{[]/.test(value)) return value;
    }
  }
  return '';
}

function stripTechnicalKeyValues(line: string): string {
  return line
    .replace(/\b(?:assignment_id|conversation_id|watch_id|worker_id|worktree|conv_id|run_id|task_id)=[^\s,;)·]+/gi, '')
    .replace(/\(\s*\)/g, '')
    .replace(/\s{2,}/g, ' ')
    .replace(/^[\s·\-:,]+|[\s·\-:,]+$/g, '')
    .trim();
}

function summarizeWorkerSettlement(text: string): InternalWakePresentation {
  const statusRaw = (
    fieldValue(text, ['status', 'outcome', 'state'])
    || /\bstatus\s*[:=]\s*([a-z_]+)/i.exec(text)?.[1]
    || (/\bcancelled\b/i.test(text) ? 'cancelled'
      : /\bfailed\b|\berror\b/i.test(text) ? 'failed'
      : /\binterrupted\b/i.test(text) ? 'interrupted' : 'completed')
  ).toLowerCase();
  const title = fieldValue(text, ['title', 'task', 'objective', 'work_item', 'assignment_title']);
  const summaryLine = fieldValue(text, ['summary', 'result', 'note', 'reason']);
  const headline = stripTechnicalKeyValues(
    title || summaryLine || firstMeaningfulLine(text, true),
  );
  if (statusRaw.includes('fail') || statusRaw.includes('error')) {
    return {
      kind: 'worker_settlement',
      tone: 'danger',
      labelKey: 'conversation.wake.workerFailed',
      labelFallback: 'Task failed',
      summary: headline,
    };
  }
  if (statusRaw.includes('cancel')) {
    return {
      kind: 'worker_settlement',
      tone: 'muted',
      labelKey: 'conversation.wake.workerCancelled',
      labelFallback: 'Task cancelled',
      summary: headline,
    };
  }
  if (statusRaw.includes('interrupt')) {
    return {
      kind: 'worker_settlement',
      tone: 'warning',
      labelKey: 'conversation.wake.workerInterrupted',
      labelFallback: 'Task interrupted',
      summary: headline,
    };
  }
  return {
    kind: 'worker_settlement',
    tone: 'success',
    labelKey: 'conversation.wake.workerCompleted',
    labelFallback: 'Task completed',
    summary: headline,
  };
}

function summarizeProjectReport(text: string): InternalWakePresentation {
  const project = fieldValue(text, ['project', 'from', 'source']);
  const title = fieldValue(text, ['title', 'subject', 'summary']);
  const kindRaw = (fieldValue(text, ['kind', 'report_kind', 'type'])
    || /kind\s*=\s*([a-z_]+)/i.exec(text)?.[1] || '').toLowerCase();
  const tone: InternalWakeTone = kindRaw === 'delivery' ? 'success'
    : kindRaw === 'decision' ? 'warning'
    : kindRaw === 'blocked' ? 'danger' : 'info';
  const summary = stripTechnicalKeyValues(
    [project, title].filter(Boolean).join(' · ') || firstMeaningfulLine(text, true),
  );
  return {
    kind: 'project_report',
    tone,
    labelKey: 'conversation.wake.projectReport',
    labelFallback: 'Project report',
    summary,
  };
}

function summarizeWatchdogNotice(text: string): InternalWakePresentation {
  const severity = (
    /severity\s*=\s*([a-z_]+)/i.exec(text)?.[1]
    || fieldValue(text, ['severity'])
  ).toLowerCase();
  const tone: InternalWakeTone = severity === 'error' || severity === 'critical' || severity === 'fatal'
    ? 'danger' : 'warning';
  const title = fieldValue(text, ['title', 'symptom', 'issue', 'summary', 'target', 'subject']);
  const summary = stripTechnicalKeyValues(title || firstMeaningfulLine(text, true));
  return {
    kind: 'watchdog_alert',
    tone,
    labelKey: 'conversation.wake.watchdogAlert',
    labelFallback: 'Health alert',
    summary,
  };
}

function summarizeWatchEvent(text: string): InternalWakePresentation {
  const event = fieldValue(text, ['event', 'transition', 'status']);
  const summary = fieldValue(text, ['summary', 'message', 'note']);
  const headline = stripTechnicalKeyValues(
    [event, summary].filter(Boolean).join(' · ') || firstMeaningfulLine(text, true),
  );
  return {
    kind: 'watch_event',
    tone: 'info',
    labelKey: 'conversation.wake.watchEvent',
    labelFallback: 'Session update',
    summary: headline,
  };
}

const KNOWN_MACHINE_HEADER_RE = /^\[(?:Worker Settlement Notice|Project report relay|Project question relay|Project message wake|Watchdog Notice|Watchdog Fault Signal|Watchdog Stalled-Lead Resume|Watchdog Scheduled Recheck|Conversation Watch Event|Restart outcome|Quiet-hours release|Commitment\b)/i;

function classifyKnownWakeText(text: string): InternalWakePresentation | null {
  const trimmed = text.trim();
  if (!trimmed) return null;
  if (/^\[Worker Settlement Notice/i.test(trimmed)) return summarizeWorkerSettlement(trimmed);
  if (/^\[Project report relay/i.test(trimmed)) return summarizeProjectReport(trimmed);
  if (/^\[Project question relay/i.test(trimmed)) {
    const project = fieldValue(trimmed, ['project', 'from']);
    const question = fieldValue(trimmed, ['question', 'title', 'summary']);
    return {
      kind: 'project_question',
      tone: 'warning',
      labelKey: 'conversation.wake.projectQuestion',
      labelFallback: 'Decision sync',
      summary: stripTechnicalKeyValues(
        [project, question].filter(Boolean).join(' · ') || firstMeaningfulLine(trimmed, true),
      ),
    };
  }
  if (/^\[Project message wake/i.test(trimmed)) {
    const project = fieldValue(trimmed, ['project', 'from', 'sender']);
    const subject = fieldValue(trimmed, ['subject', 'title', 'summary']);
    return {
      kind: 'project_message',
      tone: 'info',
      labelKey: 'conversation.wake.projectMessage',
      labelFallback: 'Project sync',
      summary: stripTechnicalKeyValues(
        [project, subject].filter(Boolean).join(' · ') || firstMeaningfulLine(trimmed, true),
      ),
    };
  }
  if (/^\[Watchdog (?:Notice|Fault Signal)/i.test(trimmed)) return summarizeWatchdogNotice(trimmed);
  if (/^\[Watchdog Stalled-Lead Resume/i.test(trimmed)) {
    return {
      kind: 'watchdog_resume',
      tone: 'warning',
      labelKey: 'conversation.wake.watchdogResume',
      labelFallback: 'Stalled resume',
      summary: stripTechnicalKeyValues(
        fieldValue(trimmed, ['project', 'target', 'summary', 'reason']) || firstMeaningfulLine(trimmed, true),
      ),
    };
  }
  if (/^\[Watchdog Scheduled Recheck/i.test(trimmed) || /^Scheduled Watchdog review:/i.test(trimmed)) {
    const inline = trimmed.replace(/^Scheduled Watchdog review:\s*/i, '');
    return {
      kind: 'watchdog_check',
      tone: 'muted',
      labelKey: 'conversation.wake.watchdogCheck',
      labelFallback: 'Scheduled check',
      summary: stripTechnicalKeyValues(firstMeaningfulLine(inline, true)),
    };
  }
  if (/^\[Conversation Watch Event/i.test(trimmed)) return summarizeWatchEvent(trimmed);
  if (/^\[(?:Restart outcome|Quiet-hours release|Commitment\b)/i.test(trimmed)) {
    return {
      kind: 'system_event',
      tone: 'info',
      labelKey: 'conversation.wake.systemEvent',
      labelFallback: 'System notice',
      summary: stripTechnicalKeyValues(firstMeaningfulLine(trimmed, true)),
    };
  }
  return null;
}

/** Classify internal coordination wakes, system notices and machine briefs so
 *  the main Lead conversation displays one compact semantic row instead of raw
 *  protocol walls. Genuine human turns, verbatim Router forwards, and user-facing
 *  Autonomous Goal continuations always return null. */
export function classifyInternalWakeTurn(
  turn: ConversationTurnViewModel | undefined,
  fallbackText?: string,
): InternalWakePresentation | null {
  if (!turn) return null;
  const origin = turn.metadata?.origin;
  if (origin?.forwardedFrom) return null;
  const raw = rawTurnInputText(turn) || fallbackText || '';

  // Router report relay turns keep actor="human" for SteerWitness storage parity.
  if (turn.kind === 'router_report_notice') {
    return summarizeProjectReport(raw);
  }

  if (turn.actor === 'human') {
    const initiator = origin?.initiator;
    if ((initiator === 'peer' || initiator === 'proactive' || initiator === 'timer' || initiator === 'brain')
        && (KNOWN_MACHINE_HEADER_RE.test(raw.trim()) || /^Scheduled Watchdog review:/i.test(raw.trim()))) {
      return classifyKnownWakeText(raw);
    }
    return null;
  }

  if (turn.actor !== 'virtual_user') return null;

  const initiator = origin?.initiator;
  // Standalone Autonomous Mode continuations are genuine goal-mode turns, not system notices.
  if (initiator === 'autopilot') return null;

  const byText = classifyKnownWakeText(raw);
  if (byText) return byText;

  if (initiator === 'brain') {
    return {
      kind: 'machine_brief',
      tone: 'muted',
      labelKey: 'conversation.machineBrief.label',
      labelFallback: 'Automatic instruction',
      summary: firstMeaningfulLine(raw),
    };
  }

  if (initiator === 'proactive' || initiator === 'timer') {
    return {
      kind: 'watchdog_check',
      tone: 'muted',
      labelKey: 'conversation.wake.watchdogCheck',
      labelFallback: 'Scheduled check',
      summary: stripTechnicalKeyValues(firstMeaningfulLine(raw, true)),
    };
  }

  if (initiator === 'peer' || initiator === 'swarm' || /^\[[A-Z][^\]]{2,80}\]/.test(raw.trim())) {
    return {
      kind: 'system_event',
      tone: 'muted',
      labelKey: 'conversation.wake.systemEvent',
      labelFallback: 'System notice',
      summary: stripTechnicalKeyValues(firstMeaningfulLine(raw, true)),
    };
  }

  // Legacy unattributed virtual_user wakes inside a Coordinator conversation.
  if (!initiator && (turn.source?.conversationId || '').startsWith('coordinator-') && raw.trim()) {
    return {
      kind: 'system_event',
      tone: 'muted',
      labelKey: 'conversation.wake.systemEvent',
      labelFallback: 'System notice',
      summary: stripTechnicalKeyValues(firstMeaningfulLine(raw, true)),
    };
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

  const settlement = turn.source?.settlement as { silent?: boolean } | undefined;
  if (settlement?.silent === true) return true;
  const rawContent = typeof turn.source?.projection?.content === 'string'
    ? turn.source.projection.content : '';
  if (stripAssistantControlTokens(rawContent).isSilent) return true;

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
