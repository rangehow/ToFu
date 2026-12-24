/** Session-free task board pinned atop the bound Coordinator conversation.
 *
 * Reads as a todo list of the Coordinator-authored board (contract
 * `progressBoard` in contracts/project_coordination_v1.schema.json): one line
 * per task with a visible status, open work first and finished work folded. Waiting conditions and cancellation reasons are visible text. Pending by
 * itself only means the Coordinator has not marked the task started. A display translation
 * (`progressTranslation`) replaces each text it covers, and an "Original"
 * toggle shows the board as written. The head is one line (title, state,
 * summary, update time) that stays readable while the card is folded.
 * Exact positive assignment receipts from the latest and explicitly identified older requests may accompany
 * authored statuses; missing receipts remain unknown, never absence or completion. A positively linked
 * Worker is one compact per-task disclosure; a task without one draws no evidence line.
 * Questions are ask_human cards in the chat. Tasks a later board omits
 * stay reachable through the footer's 历史任务 ("Task history") button
 * (coordinator-task-history.ts). Rendering reads nothing, acknowledges nothing
 * and starts no work.
 *
 * Each task expands to its own reports and files (owner request 2026-11-17):
 * with the deliverables helper attached (coordinator-task-deliverables.ts,
 * loaded on demand), a task row is a disclosure showing how many items name
 * that task, and opening it lists them. Tasks that left the board but have
 * deliverables keep their historical state, grouped separately from current
 * work. A linked delivery report and a board completion are distinct facts.
 * Unlinked items stay reachable under "Other reports and files".
 *
 * The card persists across renders: the owner's footer control (a Router's
 * Worker model) stays attached, and the fold, scroll and focus survive live
 * board updates.
 */
import { createButton, createDisclosureSummary, toast } from '../ui';
import { t } from '../i18n';
import { request as transportRequest } from '../api/transport';
import type {
  CoordinatorProgressBoard,
  CoordinatorProgressReviveRequest,
  CoordinatorProgressReviveResponse,
  CoordinatorProgressState,
  CoordinatorProgressTask,
  CoordinatorProgressTranslation,
  CoordinatorProgressWaitKind,
} from '../api/project-coordination.generated';
import type { TaskDeliverables, TaskDeliverableSummary } from './coordinator-task-deliverables';
import { folderIcon } from './project/folder-icons';
import {
  STALLED_IN_PROGRESS_PHASES,
  classifyPendingTask,
  coordinatorBlockerParts,
  coordinatorProgressHeadline,
  coordinatorTaskLimit,
  coordinatorTaskStatus,
  isOrphanedProgressEvidence,
  isRevivableWaitKind,
  reviveModeForWaitKind,
} from './coordinator-progress-summary';
import { deliverableAge } from './lead-deliverables/model';

export { coordinatorTaskLimit, coordinatorTaskStatus };

/** The helper's key of the other group (coordinator-task-deliverables.ts OTHER_TASKS), kept here so the
 * card does not load the helper module. */
const OTHER_TASKS = 'other';

function protocolDetails(payload: object, requestId?: string | null): HTMLDetailsElement {
  const details = document.createElement('details');
  details.className = 'coordinator-progress-evidence-details';
  details.append(createDisclosureSummary(document, t('projectCoordination.graph.details')));
  const code = document.createElement('code');
  if (requestId) code.dataset.requestId = requestId;
  code.textContent = JSON.stringify(payload);
  details.append(code);
  return details;
}

export interface CoordinatorProgressPruneResult {
  pruned_count: number;
  pruned_completed: number;
  pruned_cancelled: number;
  pruned_limits?: number;
  pruned_orphans: number;
  remaining_count: number;
  revision: number;
  removed_titles: string[];
}

export type CoordinatorProgressOpenQuestion = NonNullable<CoordinatorProgressState['openQuestions']>[number];

export type CoordinatorProgressView =
  | { kind: 'board'; board: CoordinatorProgressBoard; translation?: CoordinatorProgressTranslation;
      /** History identity of each board task, in board order (progressState.taskKeys). */
      taskKeys?: readonly string[]; workEvidence?: CoordinatorProgressState['workEvidence'];
      progressEvidence?: CoordinatorProgressState['progressEvidence'];
      /** Live open owner questions for cross-checking needs_owner_decision links and 1-click answer jumps. */
      openQuestions?: CoordinatorProgressState['openQuestions'];
      /** Server-computed pending wait breakdown. */
      waitDiagnostics?: CoordinatorProgressState['waitDiagnostics'];
      /** Server-projected liveness buckets (progressState.*TaskKeys): the single
       * authority for stalled, orphaned and unverified rows. */
      stalledTaskKeys?: CoordinatorProgressState['stalledTaskKeys'];
      orphanedTaskKeys?: CoordinatorProgressState['orphanedTaskKeys'];
      unverifiedTaskKeys?: CoordinatorProgressState['unverifiedTaskKeys'];
      /** Project path owning this board; enables direct 1-click owner prune & revive fallbacks. */
      projectPath?: string;
      /** Owning coordinator's display name (Global Router / watchdog / project name). */
      ownerLabel?: string }
  | { kind: 'empty'; ownerLabel?: string }
  | { kind: 'unavailable'; ownerLabel?: string };

type BoardView = Extract<CoordinatorProgressView, { kind: 'board' }>;
type WorkerPhase = NonNullable<CoordinatorProgressState['workEvidence']>['rows'][number]['phase'];
type ProgressEvidenceRow = NonNullable<CoordinatorProgressState['progressEvidence']>[number];

/** One positively linked Worker conversation: board progress evidence or a work receipt. */
interface WorkerLink {
  assignmentId: string;
  conversationId: string;
  phase: WorkerPhase;
  requestId?: string | null;
  sourceTurnId?: string | null;
  source?: ProgressEvidenceRow['source'];
  lastEvidenceAt?: number;
  failureReason?: string;
}

const WORKER_LABEL = {
  queued: 'projectCoordination.graph.status.queued',
  active: 'projectCoordination.graph.status.running',
  awaiting_review: 'projectCoordination.graph.dependency.waiting_review',
  awaiting_delivery: 'projectCoordination.graph.dependency.waiting_delivery',
  delivered: 'projectCoordination.graph.deliveryConfirmed',
  held: 'projectCoordination.graph.status.blocked',
  ended: 'projectCoordination.graph.status.ended',
  orphaned: 'coordinatorProgress.status.orphaned',
  unknown: 'projectCoordination.graph.status.unknown',
} as const satisfies Record<WorkerPhase, string>;

const LIVE_IN_PROGRESS_PHASES: ReadonlySet<string> = new Set([
  'active', 'queued', 'awaiting_review', 'awaiting_delivery', 'held',
]);

const WORKER_PHASES: ReadonlySet<string> = new Set(Object.keys(WORKER_LABEL));
const WORKER_ORDER: Readonly<Record<WorkerPhase, number>> = {
  active: 0, queued: 1, orphaned: 2, held: 3, awaiting_review: 4, awaiting_delivery: 5, delivered: 6, ended: 7, unknown: 8,
};

function orphanReasonText(reason?: string): string | undefined {
  if (!reason) return undefined;
  if (reason === 'quota_exhausted') return t('coordinatorProgress.orphanReason.quota_exhausted');
  if (reason === 'restarted' || reason === 'server_restarted') return t('coordinatorProgress.orphanReason.restarted');
  if (reason === 'orphaned_no_live_worker' || reason === 'assignment_not_found' || reason === 'no_live_worker') {
    return t('coordinatorProgress.orphanReason.no_live_worker');
  }
  return reason;
}

function workerPhase(value: string): WorkerPhase {
  return WORKER_PHASES.has(value) ? value as WorkerPhase : 'unknown';
}

/** Positive Worker links per board task, keyed by task-history identity.
 *
 * `progressEvidence` links a task through its active-dispatch blocker, frozen
 * board key, or history; the latest/older work receipts add the remaining
 * assignments. An absent link is unknown coverage and draws no row.
 */
function collectTaskWorkers(view: BoardView): Map<string, WorkerLink[]> {
  const byTask = new Map<string, Map<string, WorkerLink>>();
  const add = (taskKey: string, link: WorkerLink) => {
    let workers = byTask.get(taskKey);
    if (!workers) { workers = new Map(); byTask.set(taskKey, workers); }
    const existing = workers.get(link.assignmentId);
    if (!existing) { workers.set(link.assignmentId, { ...link }); return; }
    existing.requestId ??= link.requestId;
    existing.sourceTurnId ??= link.sourceTurnId;
    existing.source ??= link.source;
    existing.lastEvidenceAt ??= link.lastEvidenceAt;
    existing.failureReason ??= link.failureReason;
    if (existing.phase === 'unknown' && link.phase !== 'unknown') existing.phase = link.phase;
  };
  for (const row of view.progressEvidence ?? []) {
    if (!row.assignmentId || !row.conversationId) continue;
    // A closed task's board status is its outcome; its historical assignment is not a live Worker link.
    if (row.status === 'completed' || row.status === 'cancelled') continue;
    add(row.taskKey, {
      assignmentId: row.assignmentId, conversationId: row.conversationId,
      phase: workerPhase(row.phase), source: row.source, lastEvidenceAt: row.lastEvidenceAt,
      ...(row.failureReason ? { failureReason: row.failureReason } : {}),
    });
  }
  const seen = new Set<string>();
  const requests = view.workEvidence
    ? [view.workEvidence, ...(view.workEvidence.additionalRequests ?? [])] : [];
  for (const request of requests) {
    for (const receipt of request.rows) {
      if (seen.has(receipt.assignmentId)) continue;
      seen.add(receipt.assignmentId);
      const link: WorkerLink = {
        assignmentId: receipt.assignmentId, conversationId: receipt.conversationId, phase: receipt.phase,
        requestId: request.requestId, sourceTurnId: request.sourceTurnId,
      };
      for (const taskKey of receipt.taskKeys) add(taskKey, link);
    }
  }
  const result = new Map<string, WorkerLink[]>();
  for (const [taskKey, workers] of byTask) {
    result.set(taskKey, [...workers.values()].sort((a, b) => WORKER_ORDER[a.phase] - WORKER_ORDER[b.phase]));
  }
  return result;
}

export interface CoordinatorProgressPorts {
  /** Initial fold of the card and of its finished tasks; the owner keeps both across cards. */
  open: boolean;
  finishedOpen: boolean;
  toggle(open: boolean): void;
  toggleFinished(open: boolean): void;
  /** Owner control(s) kept attached at the start of the footer for the card's lifetime. */
  footer?: HTMLElement | readonly HTMLElement[];
  now?(): number;
}

/** The owner's current callbacks, bound again on every render. */
export interface CoordinatorProgressActions {
  /** Opens every task the board ever showed; never opened implicitly. */
  history(): void;
  retry(): void;
  openWorker?(conversationId: string): void;
  /** Owner-triggered 1-click cleanup of finished, limit, and orphaned board rows (preserving full history). */
  prune?(options?: { includeLimits?: boolean; onlyLimits?: boolean; onlyCancelled?: boolean }): Promise<CoordinatorProgressPruneResult | void>;
  /** Owner-triggered 1-click revival / readiness-probe wake for actionable or recheckable pending tasks. */
  revive?(request: Omit<CoordinatorProgressReviveRequest, 'path'>): Promise<CoordinatorProgressReviveResponse | void>;
  /** Jump directly to a linked live ask_human question card in the Coordinator chat. */
  openQuestion?(question: Pick<CoordinatorProgressOpenQuestion, 'conversationId' | 'turnId' | 'ordinal' | 'guidanceId'>): void;
  /** Opens the unified Attention Center focused on a specific board task or decision. */
  openAttentionItem?(target: { taskKey?: string; guidanceId?: string; conversationId?: string }): void;
  /** Opens the all-coordinators overview from the card header's 全部负责人 entry. */
  openOverview?(): void;
}

export interface CoordinatorProgressCard {
  el: HTMLDetailsElement;
  render(view: CoordinatorProgressView, actions: CoordinatorProgressActions): void;
  /** Make tasks expandable to their reports and files. */
  attachDeliverables(deliverables: TaskDeliverables): void;
  /** Repaint the last view, e.g. after the deliverables helper changed. */
  repaint(): void;
  invalidateEvidence(): boolean;
}

type Status = CoordinatorProgressTask['status'];
type RowStatus = Status | 'waiting' | 'limited' | 'dropped' | 'unknown';

const STATUS_LABEL = {
  in_progress: 'coordinatorProgress.status.in_progress',
  pending: 'coordinatorProgress.status.pending',
  waiting: 'coordinatorProgress.status.waiting',
  limited: 'coordinatorProgress.status.limited',
  completed: 'coordinatorProgress.status.completed',
  cancelled: 'coordinatorProgress.status.cancelled',
  dropped: 'coordinatorHistory.group.dropped',
  unknown: 'coordinatorProgress.status.unknown',
} as const satisfies Record<RowStatus, string>;

const WAIT_KIND_LABEL = {
  ready_to_dispatch: 'coordinatorProgress.waitKind.ready_to_dispatch',
  owner_decision: 'coordinatorProgress.waitKind.owner_decision',
  owner_action: 'coordinatorProgress.waitKind.owner_action',
  dangling_decision: 'coordinatorProgress.waitKind.dangling_decision',
  external_resource: 'coordinatorProgress.waitKind.external_resource',
  terminal_limit: 'coordinatorProgress.waitKind.terminal_limit',
  orphaned_dispatch: 'coordinatorProgress.waitKind.orphaned_dispatch',
  dependency: 'coordinatorProgress.waitKind.dependency',
} as const;
type DisplayWaitKind = keyof typeof WAIT_KIND_LABEL;
function waitKindLabelKey(kind?: CoordinatorProgressWaitKind): (typeof WAIT_KIND_LABEL)[DisplayWaitKind] | undefined {
  return kind && kind in WAIT_KIND_LABEL ? WAIT_KIND_LABEL[kind as DisplayWaitKind] : undefined;
}

const OPEN: ReadonlySet<RowStatus> = new Set(['in_progress', 'pending', 'waiting', 'limited', 'dropped', 'unknown']);
const SVG_NS = 'http://www.w3.org/2000/svg';

/* Formats for the document's current language only: a language switch replaces the cache rather
 * than accumulating one entry per locale ever seen. Each form is built on first use. */
let dateFormats: { lang: string; day: Intl.DateTimeFormat | null; date: Intl.DateTimeFormat | null } | null = null;

function cachedDateFormat(lang: string | undefined, sameDay: boolean): Intl.DateTimeFormat {
  const key = lang ?? '';
  if (!dateFormats || dateFormats.lang !== key) dateFormats = { lang: key, day: null, date: null };
  if (sameDay) {
    return dateFormats.day ??= new Intl.DateTimeFormat(lang || undefined, { hour: '2-digit', minute: '2-digit' });
  }
  return dateFormats.date ??= new Intl.DateTimeFormat(lang || undefined,
    { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

function updatedLabel(updatedAt: number, now: number): string {
  const when = new Date(updatedAt);
  const sameDay = when.toDateString() === new Date(now).toDateString();
  const time = cachedDateFormat(document.documentElement.lang, sameDay).format(when);
  const age = deliverableAge(updatedAt, now, document.documentElement.lang);
  return t('coordinatorProgress.updated', { time: age ? `${time} · ${age}` : time });
}

/* Open work is a ring, half filled while in progress; finished work is a
 * filled disc with its mark cut out, a check when done and a cross when dropped. */
export function coordinatorProgressGlyph(status: RowStatus): HTMLSpanElement {
  const mark = document.createElement('span');
  mark.className = 'coordinator-progress-glyph';
  mark.setAttribute('role', 'img');
  mark.setAttribute('aria-label', t(STATUS_LABEL[status]));
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('focusable', 'false');
  const shape = (name: string, attributes: Record<string, string>) => {
    const node = document.createElementNS(SVG_NS, name);
    for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
    svg.append(node);
  };
  if (OPEN.has(status)) {
    shape('circle', { cx: '8', cy: '8', r: '6.25', fill: 'none', stroke: 'currentColor', 'stroke-width': '1.5' });
    if (status === 'in_progress') shape('path', { d: 'M8 4.25a3.75 3.75 0 0 1 0 7.5z', fill: 'currentColor' });
    if (status === 'waiting' || status === 'limited' || status === 'dropped') shape('path', {
      d: status === 'waiting' ? 'M8 4.5v3.75l2.5 1.5' : status === 'limited' ? 'M5 6.5h6M5 9.5h6' : 'M5 8h6',
      fill: 'none', stroke: 'currentColor', 'stroke-width': '1.4', 'stroke-linecap': 'round',
    });
  } else {
    shape('circle', { cx: '8', cy: '8', r: '7', fill: 'currentColor' });
    shape('path', {
      class: 'coordinator-progress-glyph-cut', fill: 'none', 'stroke-width': '1.6',
      'stroke-linecap': 'round', 'stroke-linejoin': 'round',
      d: status === 'completed' ? 'M5 8.25l2 2 4-4.25' : 'M5.75 5.75l4.5 4.5m0-4.5-4.5 4.5',
    });
  }
  mark.append(svg);
  return mark;
}

/** Expandable row content: the task's line becomes a disclosure button with its item count. */
function expandable(row: HTMLLIElement, line: Node[], key: string, label: string, qualifiers: string[], deliverables: TaskDeliverables) {
  const count = deliverables.count(key);
  if (!count) {
    row.append(...line);
    return;
  }
  const open = deliverables.expanded(key);
  const toggle = document.createElement('button');
  toggle.type = 'button';
  toggle.className = 'coordinator-progress-task-toggle';
  toggle.setAttribute('aria-expanded', String(open));
  toggle.dataset.task = key;
  const badge = document.createElement('span');
  badge.className = 'coordinator-progress-task-count';
  badge.textContent = String(count);
  badge.title = t('coordinatorProgress.deliverables', { count });
  toggle.setAttribute('aria-label', [label, ...qualifiers, badge.title].join(' · '));
  // The archive toggle's chevron; CSS turns it right while folded.
  const chevron = folderIcon('down');
  chevron.classList.add('coordinator-progress-task-chevron');
  chevron.setAttribute('width', '12'); chevron.setAttribute('height', '12'); chevron.setAttribute('stroke-width', '2.5');
  toggle.append(...line, badge, chevron);
  toggle.addEventListener('click', () => deliverables.toggle(key));
  // Reading starts as the pointer or focus arrives, so the list is usually there by the click.
  toggle.addEventListener('pointerenter', () => deliverables.prefetch(key));
  toggle.addEventListener('focus', () => deliverables.prefetch(key));
  row.append(toggle);
  row.dataset.expandable = 'true';
  if (open) {
    const region = deliverables.region(key);
    region.setAttribute('aria-label', label);
    row.append(region);
  }
}

type Blocker = NonNullable<CoordinatorProgressTask['blocker']>;

/** The typed wait or limit of a pending row in the human's words; an id alone stays in the status badge. */
export function coordinatorBlockerText(blocker?: Blocker): string | undefined {
  if (!blocker) return undefined;
  if (blocker.kind === 'needs_external_resource') {
    return 'unavailable' in blocker
      ? `${blocker.resource} — ${blocker.limit}`
      : `${blocker.resource} — ${blocker.check}${'ownerAction' in blocker ? ` · ${blocker.ownerAction}` : ''}`;
  }
  if (blocker.kind === 'needs_owner_decision') return blocker.question;
  if (blocker.kind === 'next_action') return blocker.action;
  return undefined;
}

/** Never use an ordinary progress update as a removal or cancellation reason. */
export function coordinatorTaskExplanation(status: RowStatus, reason?: string, progress?: string,
  blocker?: Blocker): string | undefined {
  if (status === 'limited') {
    const limit = [coordinatorBlockerText(blocker), reason].filter(Boolean).join(' — ');
    return t('coordinatorProgress.limitReason', { reason: limit });
  }
  const wait = status === 'waiting' ? [coordinatorBlockerText(blocker), reason].filter(Boolean).join(' — ') : '';
  if (wait) return t('coordinatorProgress.waitReason', { reason: wait });
  if (status === 'dropped') return t('coordinatorHistory.removalUnknown');
  if (status === 'cancelled') return reason
    ? t('coordinatorProgress.cancelReason', { reason }) : t('coordinatorProgress.cancelUnknown');
  if (status === 'pending') return [t('coordinatorProgress.startUnknown'), progress].filter(Boolean).join(' ');
  return progress;
}

function taskRow(title: string, status: RowStatus | undefined, deliverables: TaskDeliverables | null,
  { key, progress, reason, blocker, written, hasDeliveryReport, stalled, orphaned, orphanReason, live, workers, waitKind, danglingNotice, rowAction }: {
    key?: string; progress?: string; reason?: string; blocker?: Blocker; written?: string; hasDeliveryReport?: boolean;
    stalled?: boolean; orphaned?: boolean; orphanReason?: string; live?: boolean; workers?: HTMLElement;
    waitKind?: CoordinatorProgressWaitKind; danglingNotice?: string; rowAction?: HTMLElement;
  } = {},
): HTMLLIElement {
  const row = document.createElement('li');
  row.className = 'coordinator-progress-task';
  row.dataset.status = status ?? 'other';
  if (stalled) row.dataset.stalled = 'true';
  if (orphaned) row.dataset.orphaned = 'true';
  if (live) row.dataset.live = 'true';
  if (waitKind) row.dataset.waitKind = waitKind;
  if (key) row.dataset.taskKey = key;
  const text = document.createElement('span');
  text.className = 'coordinator-progress-text';
  const heading = document.createElement('span');
  heading.className = 'coordinator-progress-task-line';
  const name = document.createElement('span');
  name.className = 'coordinator-progress-task-title';
  name.textContent = title;
  if (written && written !== title) name.title = written;
  heading.append(name);
  const qualifiers: string[] = [];
  if (status) {
    const badge = document.createElement('span');
    badge.className = 'coordinator-progress-task-status';
    badge.textContent = t(STATUS_LABEL[status]);
    if (live) badge.title = t('coordinatorProgress.status.liveWorker');
    qualifiers.push(badge.textContent);
    heading.append(badge);
    const waitLabelKey = waitKind && !(status === 'in_progress' && waitKind === 'orphaned_dispatch')
      ? waitKindLabelKey(waitKind)
      : undefined;
    if (waitLabelKey) {
      const kindBadge = document.createElement('span');
      kindBadge.className = 'coordinator-progress-wait-kind';
      kindBadge.dataset.waitKind = waitKind;
      kindBadge.textContent = t(waitLabelKey);
      qualifiers.push(kindBadge.textContent);
      heading.append(kindBadge);
    }
    if (orphaned && status === 'in_progress') {
      const orphanedBadge = document.createElement('span');
      orphanedBadge.className = 'coordinator-progress-task-orphaned';
      const detail = orphanReasonText(orphanReason);
      orphanedBadge.textContent = detail
        ? `${t('coordinatorProgress.status.orphaned')} · ${detail}`
        : t('coordinatorProgress.status.orphaned');
      qualifiers.push(orphanedBadge.textContent);
      heading.append(orphanedBadge);
    } else if (stalled) {
      const stalledBadge = document.createElement('span');
      stalledBadge.className = 'coordinator-progress-task-stalled';
      stalledBadge.textContent = t('coordinatorProgress.status.stalled');
      qualifiers.push(stalledBadge.textContent);
      heading.append(stalledBadge);
    }
    if (status === 'completed' && hasDeliveryReport !== undefined) {
      const evidence = document.createElement('span');
      evidence.className = 'coordinator-progress-task-evidence';
      evidence.textContent = t(hasDeliveryReport ? 'coordinatorProgress.deliveryLinked' : 'coordinatorProgress.noDeliveryReport');
      qualifiers.push(evidence.textContent);
      heading.append(evidence);
    }
  }
  text.append(heading);
  const humanExternalWait = status === 'waiting'
    && blocker?.kind === 'needs_external_resource'
    && !('unavailable' in blocker && blocker.unavailable === true)
    && 'ownerAction' in blocker
    && Boolean(blocker.ownerAction.trim());
  if (humanExternalWait && blocker?.kind === 'needs_external_resource') {
    const parts = coordinatorBlockerParts(blocker);
    const summaryLine = [parts.primary, parts.context, reason].filter(Boolean).join(' · ');
    if (summaryLine) {
      const note = document.createElement('span');
      note.className = 'coordinator-progress-task-note';
      note.textContent = t('coordinatorProgress.waitReason', { reason: summaryLine });
      qualifiers.push(note.textContent);
      text.append(note);
    }
    if (parts.check) {
      const details = document.createElement('details');
      details.className = 'coordinator-progress-check-details';
      details.append(createDisclosureSummary(document, t('attention.label.checkCondition')));
      const code = document.createElement('code');
      code.textContent = parts.check;
      details.append(code);
      text.append(details);
    }
  } else {
    const explanation = status ? coordinatorTaskExplanation(status, reason, progress, blocker) : progress;
    if (explanation) {
      const note = document.createElement('span');
      note.className = 'coordinator-progress-task-note';
      note.textContent = explanation;
      if (status === 'in_progress') note.title = explanation;
      else if (status === 'completed') row.title = explanation;
      else qualifiers.push(explanation);
      text.append(note);
    }
  }
  if (danglingNotice) {
    const notice = document.createElement('span');
    notice.className = 'coordinator-progress-dangling-note';
    notice.textContent = danglingNotice;
    qualifiers.push(danglingNotice);
    text.append(notice);
  }
  const mark = status && status !== 'unknown' ? coordinatorProgressGlyph(status) : document.createElement('span');
  if (!mark.className) mark.className = 'coordinator-progress-glyph coordinator-progress-glyph--history';
  // The visible text and the disclosure's accessible name both state the status.
  mark.setAttribute('aria-hidden', 'true');
  mark.removeAttribute('role');
  mark.removeAttribute('aria-label');
  const line = [mark, text];
  if (key && deliverables) {
    expandable(row, line, key, title, qualifiers, deliverables);
  } else {
    const main = document.createElement('span');
    main.className = 'coordinator-progress-main';
    main.append(...line);
    row.append(main);
  }
  if (rowAction) row.append(rowAction);
  if (workers) row.append(workers);
  return row;
}

function taskList(rows: HTMLLIElement[]): HTMLOListElement {
  const list = document.createElement('ol');
  list.className = 'coordinator-progress-tasks';
  list.append(...rows);
  return list;
}

function taskGroup(className: string, label: string, buildRows: () => HTMLLIElement[], open: boolean,
  remember: (open: boolean) => void): HTMLDetailsElement {
  const fold = document.createElement('details');
  fold.className = `coordinator-progress-group ${className}`;
  fold.open = open;
  let mounted = false;
  const mount = () => {
    if (mounted) return;
    mounted = true;
    fold.append(taskList(buildRows()));
  };
  fold.append(createDisclosureSummary(document, label));
  if (open) mount();
  fold.addEventListener('toggle', () => {
    if (fold.open) mount();
    remember(fold.open);
  });
  return fold;
}

export interface PrunableTaskItem {
  title: string;
  category: 'completed' | 'cancelled' | 'limit' | 'orphaned' | 'stale';
  detail?: string;
}

export interface CoordinatorProgressPruneBreakdown {
  /** Total tasks archived by the 1-click prune call (completed + cancelled + limits + orphaned). */
  total: number;
  completed: number;
  cancelled: number;
  /** Terminal external boundary rows (`needs_external_resource` with `unavailable: true`). */
  limits: number;
  orphaned: number;
  /** Stalled in_progress tasks that are not explicitly orphaned (e.g. ended/delivered/ready_to_dispatch). */
  stale: number;
  /** Tasks that will be moved from the live board into durable task history on 1-click prune. */
  items: PrunableTaskItem[];
  /** Stalled in_progress items surfaced for visibility alongside archivable items. */
  staleItems: PrunableTaskItem[];
}

export function analyzePrunableTasks(
  tasks: readonly CoordinatorProgressTask[],
  keys: readonly string[],
  evidenceByKey?: Map<string, ProgressEvidenceRow>,
  say: (text: string) => string = text => text,
  orphanedTaskKeys?: readonly string[],
): CoordinatorProgressPruneBreakdown {
  let completed = 0;
  let cancelled = 0;
  let limits = 0;
  let orphaned = 0;
  let stale = 0;
  const items: PrunableTaskItem[] = [];
  const staleItems: PrunableTaskItem[] = [];
  // Server orphanedTaskKeys are authoritative; evidence rows are the offline fallback.
  const orphanKeys = orphanedTaskKeys ? new Set(orphanedTaskKeys) : undefined;
  const isOrphan = (key: string | undefined, evidence: ProgressEvidenceRow | undefined) =>
    orphanKeys ? key !== undefined && orphanKeys.has(key)
      : Boolean(evidence && isOrphanedProgressEvidence(evidence));
  tasks.forEach((task, index) => {
    const title = say(task.title);
    if (task.status === 'completed') {
      completed += 1;
      items.push({ title, category: 'completed' });
      return;
    }
    if (task.status === 'cancelled') {
      cancelled += 1;
      items.push({ title, category: 'cancelled', detail: task.reason ? say(task.reason) : undefined });
      return;
    }
    if (task.status === 'pending' && coordinatorTaskLimit(task.blocker)) {
      limits += 1;
      items.push({ title, category: 'limit', detail: coordinatorBlockerText(task.blocker) });
      return;
    }
    const key = keys[index];
    const evidence = key ? evidenceByKey?.get(key) : undefined;
    if (task.status === 'in_progress') {
      if (isOrphan(key, evidence)) {
        orphaned += 1;
        items.push({ title, category: 'orphaned', detail: orphanReasonText(evidence?.failureReason) });
      } else if (evidence && STALLED_IN_PROGRESS_PHASES.has(evidence.phase)) {
        stale += 1;
        staleItems.push({ title, category: 'stale' });
      }
      return;
    }
    if (task.status === 'pending' && isOrphan(key, evidence)) {
      orphaned += 1;
      items.push({ title, category: 'orphaned', detail: orphanReasonText(evidence?.failureReason) });
    }
  });
  return {
    total: completed + cancelled + limits + orphaned,
    completed,
    cancelled,
    limits,
    orphaned,
    stale,
    items,
    staleItems,
  };
}

export function createCoordinatorProgress(ports: CoordinatorProgressPorts): CoordinatorProgressCard {
  let finishedOpen = ports.finishedOpen, original = false, earlierOpen = false, droppedOpen = false;
  let prunePreviewOpen = false;
  let pruning = false;
  let reviving = false;
  let pruneFeedback: { tone: 'success' | 'info' | 'warning'; text: string; boardRevision?: number } | null = null;
  const workersOpen = new Set<string>();
  let last: [CoordinatorProgressView, CoordinatorProgressActions] | null = null;
  let bodyRenderedForLast = false;
  let deliverables: TaskDeliverables | null = null;

  const card = document.createElement('details');
  card.className = 'coordinator-progress';
  card.open = ports.open;
  card.addEventListener('toggle', () => {
    if (card.open) {
      if (last && !bodyRenderedForLast) render(...last);
    } else {
      if (content.childNodes.length) content.replaceChildren();
      if (commandSlot.childNodes.length) commandSlot.replaceChildren();
      bodyRenderedForLast = false;
    }
    ports.toggle(card.open);
  });
  const head = createDisclosureSummary(document);
  head.classList.add('coordinator-progress-head');
  const body = document.createElement('div');
  body.className = 'coordinator-progress-body';
  const content = document.createElement('div');
  content.className = 'coordinator-progress-content';
  // Footer nodes are never moved by a render, so a focused or open control stays live.
  const actions = document.createElement('div');
  actions.className = 'coordinator-progress-actions';
  const commands = document.createElement('span');
  commands.className = 'coordinator-progress-commands';
  const originalToggle = createButton({ label: t('chat.bilingualOriginal'), size: 'sm', variant: 'ghost', onClick: () => {
    original = !original;
    if (last) render(...last);
  } });
  const commandSlot = document.createElement('span');
  commandSlot.className = 'coordinator-progress-command-slot';
  commands.append(originalToggle, commandSlot);
  if (ports.footer) {
    const footerNodes = Array.isArray(ports.footer) ? ports.footer : [ports.footer];
    actions.append(...footerNodes);
  }
  actions.append(commands);
  body.append(content, actions);
  card.append(head, body);

  /** The per-task Worker disclosure: a compact phase summary over the exact receipts and open actions. */
  function workerDetails(taskKey: string, workers: readonly WorkerLink[],
    openWorker?: (conversationId: string) => void): HTMLDetailsElement {
    const details = document.createElement('details');
    details.className = 'coordinator-progress-workers';
    details.dataset.task = taskKey;
    details.open = workersOpen.has(taskKey);
    details.addEventListener('toggle', () => {
      if (details.open) workersOpen.add(taskKey); else workersOpen.delete(taskKey);
    });
    const primary = workers[0];
    const summary = createDisclosureSummary(document, workers.length > 1
      ? `${t(WORKER_LABEL[primary.phase])} +${workers.length - 1}` : t(WORKER_LABEL[primary.phase]));
    summary.dataset.workerTask = taskKey;
    summary.setAttribute('aria-label', `${t('projectCoordination.graph.assignmentCoverage')} · ${t(WORKER_LABEL[primary.phase])}`);
    details.append(summary);
    const list = document.createElement('div');
    list.className = 'coordinator-progress-worker-list';
    for (const worker of workers) {
      const fact = document.createElement('div');
      fact.className = 'coordinator-progress-worker-fact';
      fact.dataset.assignmentId = worker.assignmentId;
      if (worker.requestId) fact.dataset.requestId = worker.requestId;
      const phase = document.createElement('span');
      phase.className = 'coordinator-progress-worker-phase';
      phase.textContent = t(WORKER_LABEL[worker.phase]);
      fact.append(phase);
      const failureSummary = orphanReasonText(worker.failureReason);
      if (failureSummary) {
        const errEl = document.createElement('span');
        errEl.className = 'coordinator-progress-worker-error';
        errEl.textContent = failureSummary.split(/\r?\n/)[0].trim().slice(0, 140);
        errEl.title = failureSummary;
        fact.append(errEl);
      }
      if (worker.lastEvidenceAt) {
        const time = document.createElement('time');
        time.className = 'coordinator-progress-worker-time';
        time.dateTime = new Date(worker.lastEvidenceAt).toISOString();
        time.textContent = deliverableAge(worker.lastEvidenceAt, ports.now?.() ?? Date.now(), document.documentElement.lang);
        if (time.textContent) fact.append(time);
      }
      fact.append(protocolDetails({
        requestId: worker.requestId ?? null, sourceTurnId: worker.sourceTurnId ?? null,
        assignmentId: worker.assignmentId, phase: worker.phase,
        ...(worker.source ? { source: worker.source } : {}),
        ...(worker.lastEvidenceAt ? { lastEvidenceAt: worker.lastEvidenceAt } : {}),
      }, worker.requestId));
      if (openWorker) fact.append(createButton({
        label: t('projectCoordination.openWorker'), size: 'sm', variant: 'ghost',
        onClick: () => openWorker(worker.conversationId),
      }));
      list.append(fact);
    }
    details.append(list);
    return details;
  }

  function reviveActionLabel(waitKind: CoordinatorProgressWaitKind): string {
    if (waitKind === 'owner_action') return t('coordinatorProgress.reviveRow.owner_action');
    if (waitKind === 'dangling_decision') return t('coordinatorProgress.reviveRow.dangling');
    if (waitKind === 'external_resource') return t('coordinatorProgress.reviveRow.external');
    return t('coordinatorProgress.reviveRow.ready');
  }

  function taskGroups(tasks: readonly CoordinatorProgressTask[], keys: readonly string[], say: (text: string) => string,
    workersByKey: Map<string, WorkerLink[]>, openWorker?: (conversationId: string) => void,
    evidenceByKey?: Map<string, ProgressEvidenceRow>,
    options?: {
      openQuestions?: CoordinatorProgressState['openQuestions'];
      canRevive?: boolean;
      canArchiveLimits?: boolean;
      onReviveTask?: (taskKey: string | undefined, waitKind: CoordinatorProgressWaitKind, trigger: HTMLButtonElement) => void;
      onOpenQuestion?: (question: CoordinatorProgressOpenQuestion) => void;
      onOpenAttention?: (target: { taskKey?: string; guidanceId?: string; conversationId?: string }) => void;
      onArchiveLimits?: (trigger: HTMLButtonElement) => void;
    }) {
    const current = new Set(keys);
    const earlier = deliverables?.tasks().filter(task => !current.has(task.key)) ?? [];
    const reportByKey = new Map(deliverables?.tasks().map(task => [task.key, task.hasDeliveryReport]));
    const openQuestionList = options?.openQuestions;
    const openQuestionIds = openQuestionList !== undefined
      ? new Set(openQuestionList.map(q => q.guidanceId.trim()).filter(Boolean))
      : undefined;
    const openQuestionById = new Map<string, CoordinatorProgressOpenQuestion>();
    for (const q of openQuestionList ?? []) {
      const id = q.guidanceId.trim();
      if (id) openQuestionById.set(id, q);
    }
    const inProgressLive: HTMLLIElement[] = [];
    const inProgressOrphaned: HTMLLIElement[] = [];
    const inProgressNeutral: HTMLLIElement[] = [];
    const inProgressStalled: HTMLLIElement[] = [];
    const waitingRows: HTMLLIElement[] = [];
    const limitedRows: HTMLLIElement[] = [];
    const pendingRows: HTMLLIElement[] = [];
    const completedBuilders: Array<() => HTMLLIElement> = [];
    const cancelledBuilders: Array<() => HTMLLIElement> = [];
    const droppedBuilders: Array<() => HTMLLIElement> = [];
    const unknownBuilders: Array<() => HTMLLIElement> = [];
    let revivableCount = 0;

    tasks.forEach((task, index) => {
      const key = keys[index];
      const status = coordinatorTaskStatus(task.status, task.reason, task.blocker);
      const linked = key ? workersByKey.get(key) ?? [] : [];
      const evidence = key ? evidenceByKey?.get(key) : undefined;
      const waitKind = classifyPendingTask(task, evidence, openQuestionIds);
      const orphaned = (status === 'in_progress' && isOrphanedProgressEvidence(evidence))
        || waitKind === 'orphaned_dispatch';
      const stalled = (status === 'in_progress' && orphaned) || (status === 'in_progress' && !!evidence
        && STALLED_IN_PROGRESS_PHASES.has(evidence.phase));
      const live = status === 'in_progress' && !stalled && !!evidence
        && LIVE_IN_PROGRESS_PHASES.has(evidence.phase) && evidence.live !== false;
      if (isRevivableWaitKind(waitKind)) revivableCount += 1;

      const danglingNotice = waitKind === 'dangling_decision'
        ? t('coordinatorProgress.danglingNotice')
        : undefined;

      let rowAction: HTMLElement | undefined;
      if (waitKind === 'owner_decision') {
        const qid = (task.blocker?.kind === 'needs_owner_decision' ? task.blocker.questionId : evidence?.questionId)?.trim();
        const matched = qid ? openQuestionById.get(qid) : undefined;
        if (options?.onOpenAttention) {
          const btn = createButton({
            label: t('coordinatorProgress.answerQuestion'),
            size: 'sm',
            variant: 'ghost',
            onClick: () => options.onOpenAttention!({
              ...(key ? { taskKey: key } : {}),
              ...(qid ? { guidanceId: qid } : {}),
            }),
          });
          btn.classList.add('coordinator-progress-row-action');
          btn.dataset.action = 'answer-question';
          if (qid) btn.dataset.guidanceId = qid;
          if (key) btn.dataset.taskKey = key;
          rowAction = btn;
        } else if (matched && options?.onOpenQuestion) {
          const btn = createButton({
            label: t('coordinatorProgress.answerQuestion'),
            size: 'sm',
            variant: 'ghost',
            onClick: () => options.onOpenQuestion!(matched),
          });
          btn.classList.add('coordinator-progress-row-action');
          btn.dataset.action = 'answer-question';
          btn.dataset.guidanceId = matched.guidanceId;
          rowAction = btn;
        }
      } else if (waitKind === 'owner_action') {
        const buttons: HTMLButtonElement[] = [];
        if (options?.onOpenAttention) {
          const openBtn = createButton({
            label: t('coordinatorProgress.handleAction'),
            size: 'sm',
            variant: 'ghost',
            onClick: () => options.onOpenAttention!({ ...(key ? { taskKey: key } : {}) }),
          });
          openBtn.dataset.action = 'open-attention';
          if (key) openBtn.dataset.taskKey = key;
          buttons.push(openBtn);
        }
        if (options?.canRevive && options.onReviveTask) {
          const recheckBtn = createButton({
            label: reviveActionLabel('owner_action'),
            size: 'sm',
            variant: 'ghost',
            onClick: () => options.onReviveTask!(key, 'owner_action', recheckBtn),
          });
          recheckBtn.dataset.action = 'revive-task';
          recheckBtn.dataset.waitKind = 'owner_action';
          if (key) recheckBtn.dataset.taskKey = key;
          recheckBtn.disabled = reviving;
          buttons.push(recheckBtn);
        }
        if (buttons.length === 1) {
          buttons[0].classList.add('coordinator-progress-row-action');
          rowAction = buttons[0];
        } else if (buttons.length > 1) {
          const group = document.createElement('span');
          group.className = 'coordinator-progress-row-actions';
          group.append(...buttons);
          rowAction = group;
        }
      } else if (waitKind && isRevivableWaitKind(waitKind) && options?.canRevive && options.onReviveTask) {
        const btn = createButton({
          label: reviveActionLabel(waitKind),
          size: 'sm',
          variant: 'ghost',
          onClick: () => options.onReviveTask!(key, waitKind, btn),
        });
        btn.classList.add('coordinator-progress-row-action');
        btn.dataset.action = 'revive-task';
        btn.dataset.waitKind = waitKind;
        if (key) btn.dataset.taskKey = key;
        btn.disabled = reviving;
        rowAction = btn;
      }

      const build = () => taskRow(say(task.title), status, deliverables, {
        key, progress: task.progress ? say(task.progress) : undefined, reason: task.reason ? say(task.reason) : undefined,
        blocker: task.blocker, hasDeliveryReport: reportByKey.get(key), stalled, orphaned,
        orphanReason: evidence?.failureReason, live, waitKind, danglingNotice, rowAction,
        workers: key && linked.length ? workerDetails(key, linked, openWorker) : undefined,
      });
      if (status === 'in_progress') {
        const item = build();
        if (orphaned) inProgressOrphaned.push(item);
        else if (stalled) inProgressStalled.push(item);
        else if (live) inProgressLive.push(item);
        else inProgressNeutral.push(item);
      } else if (status === 'waiting') {
        waitingRows.push(build());
      } else if (status === 'limited') {
        limitedRows.push(build());
      } else if (status === 'pending') {
        pendingRows.push(build());
      } else if (status === 'completed') {
        completedBuilders.push(build);
      } else if (status === 'cancelled') {
        cancelledBuilders.push(build);
      }
    });
    const archived = (task: TaskDeliverableSummary) => {
      const status = task.archivedGroup ?? 'unknown';
      const build = () => taskRow(original ? task.title : task.translation?.title ?? task.title, status, deliverables, {
        key: task.key, written: task.title, hasDeliveryReport: task.hasDeliveryReport,
        reason: original ? task.reason : task.translation?.reason ?? task.reason,
      });
      if (status === 'dropped') droppedBuilders.push(build);
      else if (status === 'completed') completedBuilders.push(build);
      else if (status === 'cancelled') cancelledBuilders.push(build);
      else unknownBuilders.push(build);
    };
    earlier.forEach(archived);
    const nodes: Node[] = [];
    const open = [...inProgressLive, ...inProgressOrphaned, ...inProgressNeutral, ...inProgressStalled, ...waitingRows, ...pendingRows];
    if (open.length) nodes.push(taskList(open));
    if (limitedRows.length) {
      const limitsSection = document.createElement('section');
      limitsSection.className = 'coordinator-progress-limits';
      limitsSection.dataset.section = 'limits';
      const limitsHead = document.createElement('div');
      limitsHead.className = 'coordinator-progress-limits-head';
      const limitsTitle = document.createElement('span');
      limitsTitle.className = 'coordinator-progress-limits-title';
      limitsTitle.textContent = t('coordinatorProgress.limitsHeading', { count: limitedRows.length });
      limitsHead.append(limitsTitle);
      if (options?.canArchiveLimits && options.onArchiveLimits) {
        const archiveBtn = createButton({
          label: t('coordinatorProgress.archiveLimitsAction'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => options.onArchiveLimits!(archiveBtn),
        });
        archiveBtn.dataset.action = 'archive-limits';
        archiveBtn.disabled = pruning;
        limitsHead.append(archiveBtn);
      }
      limitsSection.append(limitsHead, taskList(limitedRows));
      nodes.push(limitsSection);
    }
    if (droppedBuilders.length) {
      const label = t('coordinatorHistory.chip', { label: t(STATUS_LABEL.dropped), n: droppedBuilders.length });
      nodes.push(taskGroup('coordinator-progress-dropped', label, () => droppedBuilders.map(fn => fn()), droppedOpen,
        open => { droppedOpen = open; }));
    }
    const finishedBuilders = [...completedBuilders, ...cancelledBuilders];
    if (finishedBuilders.length) {
      nodes.push(taskGroup('coordinator-progress-finished', t('coordinatorProgress.finished', { count: finishedBuilders.length }),
        () => finishedBuilders.map(fn => fn()), finishedOpen, open => { finishedOpen = open; ports.toggleFinished(open); }));
    }
    if (unknownBuilders.length) {
      nodes.push(taskGroup('coordinator-progress-earlier', t('coordinatorProgress.earlier', { count: unknownBuilders.length }),
        () => unknownBuilders.map(fn => fn()), earlierOpen, open => { earlierOpen = open; }));
    }
    if (deliverables?.count(OTHER_TASKS)) {
      const list = taskList([taskRow(t('coordinatorProgress.other'), undefined, deliverables, { key: OTHER_TASKS })]);
      list.classList.add('coordinator-progress-other');
      nodes.push(list);
    }
    return {
      nodes,
      revivableCount,
      translated: earlier.some(task => task.translation &&
        (task.translation.title !== task.title || (task.translation.reason && task.translation.reason !== task.reason))),
    };
  }

  function hasEarlierTranslation(keys: readonly string[]): boolean {
    if (!deliverables) return false;
    const current = keys.length ? new Set(keys) : null;
    return deliverables.tasks().some(task => (!current || !current.has(task.key))
      && Boolean(task.translation && (task.translation.title !== task.title
        || (task.translation.reason && task.translation.reason !== task.reason))));
  }

  function render(view: CoordinatorProgressView, actionPorts: CoordinatorProgressActions) {
    last = [view, actionPorts];
    // Building the new task groups moves retained deliverables out of the live card.
    const focused = document.activeElement instanceof HTMLElement && content.contains(document.activeElement)
      ? document.activeElement : null;
    card.dataset.state = view.kind;
    const title = document.createElement('span');
    title.className = 'coordinator-progress-title';
    title.append(t('coordinatorProgress.title'));
    const ownerLabel = typeof view.ownerLabel === 'string' ? view.ownerLabel.trim() : '';
    if (ownerLabel) {
      title.append(document.createTextNode(' · '));
      const owner = document.createElement('span');
      owner.className = 'coordinator-progress-owner';
      owner.textContent = ownerLabel;
      title.append(owner);
    }
    const headNodes: Node[] = [title];
    if (actionPorts.openOverview) {
      const overview = createButton({
        label: t('coordinatorProgress.overviewEntry'), size: 'sm', variant: 'ghost',
        onClick: () => actionPorts.openOverview?.(),
      });
      overview.classList.add('coordinator-progress-overview-entry');
      overview.dataset.coordinationFocus = 'overview';
      overview.setAttribute('aria-haspopup', 'dialog');
      // The header is a summary element: opening the overview must not also fold the card.
      overview.addEventListener('click', event => { event.preventDefault(); event.stopPropagation(); });
      headNodes.push(overview);
    }
    const headline = (text: string) => {
      const line = document.createElement('span');
      line.className = 'coordinator-progress-summary';
      line.textContent = text;
      headNodes.push(line);
      return line;
    };
    const contentNodes: Node[] = [];
    const commandNodes: Node[] = [];
    let translated = false;

    if (view.kind === 'unavailable') {
      headline(t('coordinatorProgress.unavailable')).setAttribute('role', 'status');
      if (card.open) {
        commandNodes.push(createButton({ label: t('projectCoordination.retry'), size: 'sm', variant: 'ghost', onClick: actionPorts.retry }));
      }
    } else if (view.kind === 'empty') {
      headline(t('coordinatorProgress.empty'));
    } else {
      const { board, translation } = view;
      translated = !!translation?.texts.some(entry => entry.text !== entry.source);
      const keys = view.taskKeys?.length === board.tasks.length ? view.taskKeys : [];
      const keyBuckets = view.stalledTaskKeys !== undefined || view.orphanedTaskKeys !== undefined
        || view.unverifiedTaskKeys !== undefined
        ? { stalledTaskKeys: view.stalledTaskKeys, orphanedTaskKeys: view.orphanedTaskKeys,
            unverifiedTaskKeys: view.unverifiedTaskKeys }
        : undefined;
      const state = coordinatorProgressHeadline(
        board, view.progressEvidence, keys.length ? keys : undefined, 'board', keyBuckets,
      );
      if (state) {
        const tally = document.createElement('span');
        tally.className = 'coordinator-progress-tally';
        tally.textContent = state;
        headNodes.push(tally);
      }
      const shown = card.open && translated && !original && translation
        ? new Map(translation.texts.map(entry => [entry.source, entry.text])) : null;
      const say = (text: string) => shown?.get(text) ?? text;
      const summaryText = card.open
        ? say(board.summary)
        : translated && !original
          ? (translation?.texts.find(entry => entry.source === board.summary)?.text ?? board.summary)
          : board.summary;
      headline(summaryText);
      const updated = document.createElement('time');
      updated.className = 'coordinator-progress-updated';
      updated.dateTime = new Date(board.updatedAt).toISOString();
      updated.textContent = updatedLabel(board.updatedAt, ports.now?.() ?? Date.now());
      headNodes.push(updated);
      if (pruneFeedback && pruneFeedback.boardRevision !== undefined
        && board.revision > pruneFeedback.boardRevision) {
        pruneFeedback = null;
      }

      if (!card.open) {
        translated ||= hasEarlierTranslation(keys);
      } else {
      const evidenceByKey = view.progressEvidence
        ? new Map(view.progressEvidence.map(row => [row.taskKey, row])) : undefined;
      const pruneBreakdown = analyzePrunableTasks(
        board.tasks, keys, evidenceByKey, say, view.orphanedTaskKeys,
      );
      const prunableCount = pruneBreakdown.total;
      const canPrune = Boolean(actionPorts.prune || view.projectPath);
      const canRevive = Boolean(actionPorts.revive || view.projectPath);

      const paintInlineFeedback = () => {
        if (!card.open || !bodyRenderedForLast || !(pruneFeedback && last && last[0].kind === 'board' && last[0].board === board)) return;
        let hygieneHost = card.querySelector<HTMLElement>('.coordinator-progress-hygiene');
        if (!hygieneHost) {
          hygieneHost = document.createElement('div');
          hygieneHost.className = 'coordinator-progress-hygiene';
          content.append(hygieneHost);
        }
        let badge = hygieneHost.querySelector<HTMLElement>('.coordinator-progress-prune-feedback');
        if (!badge) {
          badge = document.createElement('div');
          badge.className = 'coordinator-progress-prune-feedback';
          badge.setAttribute('role', 'status');
          hygieneHost.append(badge);
        }
        badge.dataset.tone = pruneFeedback.tone;
        badge.textContent = pruneFeedback.text;
      };

      const executePrune = async (
        trigger: HTMLButtonElement,
        opts: { onlyLimits?: boolean; includeLimits?: boolean; onlyCancelled?: boolean },
      ) => {
        if (pruning) return;
        pruning = true;
        trigger.disabled = true;
        trigger.setAttribute('aria-busy', 'true');
        try {
          const requestPrune = async (
            options: { onlyLimits?: boolean; includeLimits?: boolean; onlyCancelled?: boolean },
          ): Promise<CoordinatorProgressPruneResult | void> => {
            if (actionPorts.prune) {
              if (options.onlyCancelled || options.onlyLimits || options.includeLimits) {
                return await actionPorts.prune(options);
              }
              return await actionPorts.prune();
            }
            return await transportRequest<CoordinatorProgressPruneResult>(
              '/api/v4/project/coordination/progress/prune',
              {
                method: 'POST',
                json: options.onlyCancelled
                  ? { path: view.projectPath, prune_cancelled: true }
                  : options.onlyLimits
                    ? {
                        path: view.projectPath,
                        prune_completed: false,
                        prune_cancelled: false,
                        prune_limits: true,
                        prune_orphaned_dispatches: false,
                      }
                    : {
                        path: view.projectPath,
                        prune_completed: true,
                        prune_cancelled: true,
                        ...(options.includeLimits ? { prune_limits: true } : {}),
                        prune_orphaned_dispatches: true,
                      },
                onError: 'throw',
              },
            );
          };
          const result = await requestPrune(opts);
          if (result && typeof result.pruned_count === 'number') {
            // The handler rewrites open limit/orphan rows in place to cancelled + explicit
            // reason instead of dropping them, and returns no converted-row count
            // (pruned_limits / pruned_orphans stay 0). The pre-click board breakdown names
            // the rows this request targets, so those are the rows marked cancelled below.
            const converted = opts.onlyCancelled
              ? 0
              : opts.onlyLimits
                ? pruneBreakdown.limits
                : pruneBreakdown.orphaned + (opts.includeLimits ? pruneBreakdown.limits : 0);
            if (converted > 0) {
              const marked = t('coordinatorProgress.pruneMarkedCancelled', { count: converted });
              toast(marked, { variant: 'info' });
              pruneFeedback = {
                tone: 'info',
                text: marked,
                boardRevision: typeof result.revision === 'number' ? result.revision : board.revision,
              };
              // A follow-up prune_cancelled archives every cancelled row with its reason; its
              // pruned_count is the real archived total (pre-existing cancelled rows included).
              const archived = await requestPrune({ onlyCancelled: true });
              const archivedCount = archived && typeof archived.pruned_count === 'number' ? archived.pruned_count : 0;
              const remaining = archived && typeof archived.remaining_count === 'number'
                ? archived.remaining_count
                : result.remaining_count;
              const deleted = result.pruned_count + archivedCount;
              if (deleted > 0) {
                const message = t('coordinatorProgress.prunedToast', { count: deleted, remaining });
                toast(message, { variant: 'success' });
                pruneFeedback = {
                  tone: 'success',
                  text: message,
                  boardRevision: archived && typeof archived.revision === 'number'
                    ? archived.revision
                    : (result.revision ?? board.revision),
                };
                prunePreviewOpen = false;
              } else {
                pruneFeedback.boardRevision = archived && typeof archived.revision === 'number'
                  ? archived.revision
                  : pruneFeedback.boardRevision;
              }
            } else if (result.pruned_count > 0) {
              const message = t('coordinatorProgress.prunedToast', {
                count: result.pruned_count,
                remaining: result.remaining_count,
              });
              toast(message, { variant: 'success' });
              pruneFeedback = {
                tone: 'success',
                text: message,
                boardRevision: typeof result.revision === 'number' ? result.revision : board.revision,
              };
              prunePreviewOpen = false;
            } else {
              const message = t('coordinatorProgress.pruneNone');
              toast(message, { variant: 'info' });
              pruneFeedback = { tone: 'info', text: message, boardRevision: board.revision };
            }
          }
          if (!actionPorts.prune) actionPorts.retry();
        } catch (error) {
          const detail = error instanceof Error && error.message
            ? error.message
            : t('coordinatorProgress.pruneFailed');
          toast(detail, { variant: 'warning' });
          pruneFeedback = { tone: 'warning', text: detail, boardRevision: board.revision };
        } finally {
          pruning = false;
          trigger.disabled = false;
          trigger.removeAttribute('aria-busy');
          paintInlineFeedback();
        }
      };

      const executeRevive = async (
        request: Omit<CoordinatorProgressReviveRequest, 'path'>,
        trigger: HTMLButtonElement,
      ) => {
        if (reviving) return;
        reviving = true;
        trigger.disabled = true;
        trigger.setAttribute('aria-busy', 'true');
        try {
          const result = actionPorts.revive
            ? await actionPorts.revive(request)
            : await transportRequest<CoordinatorProgressReviveResponse>(
              '/api/v4/project/coordination/progress/revive',
              {
                method: 'POST',
                json: {
                  path: view.projectPath,
                  ...request,
                },
                onError: 'throw',
              },
            );
          if (result && typeof result.disposition === 'string') {
            if (result.disposition === 'woken') {
              const count = typeof result.targetedCount === 'number' ? result.targetedCount : 0;
              const message = t('coordinatorProgress.revivedToast', { count });
              toast(message, { variant: 'success' });
              pruneFeedback = { tone: 'success', text: message, boardRevision: board.revision };
            } else if (result.disposition === 'already_running') {
              const message = t('coordinatorProgress.reviveAlreadyRunning');
              toast(message, { variant: 'info' });
              pruneFeedback = { tone: 'info', text: message, boardRevision: board.revision };
            } else {
              const message = t('coordinatorProgress.reviveNothing');
              toast(message, { variant: 'info' });
              pruneFeedback = { tone: 'info', text: message, boardRevision: board.revision };
            }
          }
          if (!actionPorts.revive) actionPorts.retry();
        } catch (error) {
          const detail = error instanceof Error && error.message
            ? error.message
            : t('coordinatorProgress.reviveFailed');
          toast(detail, { variant: 'warning' });
          pruneFeedback = { tone: 'warning', text: detail, boardRevision: board.revision };
        } finally {
          reviving = false;
          trigger.disabled = false;
          trigger.removeAttribute('aria-busy');
          paintInlineFeedback();
        }
      };

      const groups = taskGroups(board.tasks, keys, say, collectTaskWorkers(view), actionPorts.openWorker, evidenceByKey, {
        openQuestions: view.openQuestions,
        canRevive,
        canArchiveLimits: canPrune,
        onReviveTask: (taskKey, waitKind, btn) => {
          void executeRevive(
            {
              ...(taskKey ? { task_keys: [taskKey] } : {}),
              mode: reviveModeForWaitKind(waitKind),
            },
            btn,
          );
        },
        onOpenQuestion: actionPorts.openQuestion,
        onOpenAttention: actionPorts.openAttentionItem,
        onArchiveLimits: btn => {
          void executePrune(btn, { onlyLimits: true });
        },
      });
      const revivableCount = view.waitDiagnostics?.actionableReviveCount ?? groups.revivableCount;
      const seenAssignments = new Set<string>();
      const receipts = view.workEvidence ? [view.workEvidence, ...(view.workEvidence.additionalRequests ?? [])]
        .flatMap(request => request.rows.filter(receipt => {
          if (seenAssignments.has(receipt.assignmentId)) return false;
          seenAssignments.add(receipt.assignmentId);
          return true;
        }).map(receipt => ({ ...receipt, requestId: request.requestId, sourceTurnId: request.sourceTurnId }))) : [];
      const coverage = document.createElement('div');
      coverage.className = 'coordinator-progress-evidence-scope';
      // A readable request means linked assignment coverage is unknown, never that the authored board is unavailable.
      coverage.append(document.createTextNode(receipts.length
        ? `${t('projectCoordination.graph.assignmentCoverage')} ${t('projectCoordination.graph.bounded')}`
        : view.workEvidence?.requestId ? t('projectCoordination.graph.workCoverage')
          : t('projectCoordination.graph.assignmentsUnavailable')));
      if (view.workEvidence?.requestId) coverage.append(protocolDetails({
        scope: view.workEvidence.scope, coverage: view.workEvidence.coverage,
        requestId: view.workEvidence.requestId, sourceTurnId: view.workEvidence.sourceTurnId,
      }, view.workEvidence.requestId));

      const hygieneNodes: Node[] = [];
      if ((canPrune && (prunableCount > 0 || pruneBreakdown.stale > 0)) || pruneFeedback) {
        const hygiene = document.createElement('div');
        hygiene.className = 'coordinator-progress-hygiene';
        hygiene.dataset.prunableCount = String(prunableCount);
        if (canPrune && (prunableCount > 0 || pruneBreakdown.stale > 0)) {
          const chips = document.createElement('div');
          chips.className = 'coordinator-progress-hygiene-chips';
          const addChip = (kind: PrunableTaskItem['category'], labelText: string) => {
            const chip = document.createElement('span');
            chip.className = 'coordinator-progress-hygiene-chip';
            chip.dataset.hygieneKind = kind;
            chip.textContent = labelText;
            chips.append(chip);
          };
          if (pruneBreakdown.completed > 0) {
            addChip('completed', t('coordinatorProgress.pruneCount.completed', { count: pruneBreakdown.completed }));
          }
          if (pruneBreakdown.cancelled > 0) {
            addChip('cancelled', t('coordinatorProgress.pruneCount.cancelled', { count: pruneBreakdown.cancelled }));
          }
          if (pruneBreakdown.limits > 0) {
            addChip('limit', t('coordinatorProgress.pruneCount.limits', { count: pruneBreakdown.limits }));
          }
          if (pruneBreakdown.orphaned > 0) {
            addChip('orphaned', t('coordinatorProgress.pruneCount.orphaned', { count: pruneBreakdown.orphaned }));
          }
          if (pruneBreakdown.stale > 0) {
            addChip('stale', t('coordinatorProgress.pruneCount.stale', { count: pruneBreakdown.stale }));
          }
          hygiene.append(chips);
        }

        if (canPrune && pruneBreakdown.items.length > 0) {
          const preview = document.createElement('details');
          preview.className = 'coordinator-progress-prune-preview';
          preview.open = prunePreviewOpen;
          const summary = createDisclosureSummary(
            document,
            t('coordinatorProgress.prunePreviewToggle', { count: pruneBreakdown.items.length }),
          );
          preview.append(summary);

          let previewMounted = false;
          const mountPreview = () => {
            if (previewMounted) return;
            previewMounted = true;
            const previewBody = document.createElement('div');
            previewBody.className = 'coordinator-progress-prune-preview-body';
            const note = document.createElement('p');
            note.className = 'coordinator-progress-prune-preview-note';
            note.textContent = t('coordinatorProgress.prunePreviewNote');
            previewBody.append(note);

            const previewList = document.createElement('ul');
            previewList.className = 'coordinator-progress-prune-preview-list';
            for (const item of pruneBreakdown.items) {
              const li = document.createElement('li');
              li.className = 'coordinator-progress-prune-preview-item';
              li.dataset.hygieneKind = item.category;
              const kindPill = document.createElement('span');
              kindPill.className = 'coordinator-progress-prune-preview-kind';
              kindPill.textContent = item.category === 'orphaned'
                ? t('coordinatorProgress.status.orphaned')
                : item.category === 'limit'
                  ? t('coordinatorProgress.waitKind.terminal_limit')
                  : item.category === 'stale'
                    ? t('coordinatorProgress.status.stalled')
                    : t(STATUS_LABEL[item.category]);
              const titleEl = document.createElement('span');
              titleEl.className = 'coordinator-progress-prune-preview-title';
              titleEl.textContent = item.title;
              li.append(kindPill, titleEl);
              if (item.detail) {
                const detailEl = document.createElement('span');
                detailEl.className = 'coordinator-progress-prune-preview-detail';
                detailEl.textContent = item.detail;
                li.append(detailEl);
              }
              previewList.append(li);
            }
            previewBody.append(previewList);
            preview.append(previewBody);
          };
          if (prunePreviewOpen) mountPreview();
          preview.addEventListener('toggle', () => {
            prunePreviewOpen = preview.open;
            if (preview.open) mountPreview();
          });
          hygiene.append(preview);
        }

        if (pruneFeedback) {
          const feedbackBadge = document.createElement('div');
          feedbackBadge.className = 'coordinator-progress-prune-feedback';
          feedbackBadge.dataset.tone = pruneFeedback.tone;
          feedbackBadge.setAttribute('role', 'status');
          const msg = document.createElement('span');
          msg.textContent = pruneFeedback.text;
          feedbackBadge.append(msg);
          hygiene.append(feedbackBadge);
        }
        hygieneNodes.push(hygiene);
      }

      contentNodes.push(...groups.nodes, ...hygieneNodes, coverage);
      translated ||= groups.translated;
      if (revivableCount > 0 && canRevive) {
        const reviveButton = createButton({
          label: t('coordinatorProgress.reviveAction'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            void executeRevive({ mode: 'all' }, reviveButton);
          },
        });
        reviveButton.dataset.action = 'revive-board';
        reviveButton.dataset.reviveCount = String(revivableCount);
        reviveButton.disabled = reviving;
        if (reviving) reviveButton.setAttribute('aria-busy', 'true');
        reviveButton.setAttribute('aria-label', t('coordinatorProgress.reviveActionAria', { count: revivableCount }));
        reviveButton.title = t('coordinatorProgress.reviveActionAria', { count: revivableCount });
        commandNodes.push(reviveButton);
      }
      if (prunableCount > 0 && canPrune) {
        const pruneButton = createButton({
          label: t('coordinatorProgress.pruneAction'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            void executePrune(pruneButton, { includeLimits: pruneBreakdown.limits > 0 });
          },
        });
        pruneButton.dataset.action = 'prune-board';
        pruneButton.dataset.pruneCount = String(prunableCount);
        pruneButton.disabled = pruning;
        if (pruning) pruneButton.setAttribute('aria-busy', 'true');
        pruneButton.setAttribute('aria-label', t('coordinatorProgress.pruneActionAria', { count: prunableCount }));
        pruneButton.title = t('coordinatorProgress.pruneActionAria', { count: prunableCount });
        commandNodes.push(pruneButton);
      }
      }
    }
    if (view.kind === 'empty') {
      if (card.open) {
        const groups = taskGroups([], [], text => text, new Map());
        contentNodes.push(...groups.nodes);
        translated = groups.translated;
      } else {
        translated = hasEarlierTranslation([]);
      }
    }
    originalToggle.textContent = t('chat.bilingualOriginal');
    originalToggle.hidden = !translated;
    originalToggle.setAttribute('aria-pressed', String(translated && original));
    if (!card.open) {
      head.replaceChildren(...headNodes);
      if (content.childNodes.length) content.replaceChildren();
      if (commandSlot.childNodes.length) commandSlot.replaceChildren();
      bodyRenderedForLast = false;
      return;
    }
    commandNodes.push(createButton({ label: t('coordinatorProgress.history'), size: 'sm', variant: 'ghost', onClick: actionPorts.history }));
    // A task toggle or Worker summary is rebuilt by every paint; keep keyboard focus on the same control.
    const focusedTask = focused?.closest<HTMLElement>('.coordinator-progress-task-toggle')?.dataset.task;
    const focusedWorker = focused?.closest<HTMLElement>('.coordinator-progress-workers')?.dataset.task;
    head.replaceChildren(...headNodes);
    content.replaceChildren(...contentNodes);
    if (focused && content.contains(focused)) {
      focused.focus({ preventScroll: true });
    } else if (focusedTask) {
      content.querySelector<HTMLElement>(`.coordinator-progress-task-toggle[data-task="${focusedTask}"]`)?.focus();
    }
    if (focusedWorker) {
      content.querySelector<HTMLElement>(`.coordinator-progress-workers[data-task="${focusedWorker}"] > summary`)?.focus();
    }
    commandSlot.replaceChildren(...commandNodes);
    bodyRenderedForLast = true;
  }

  return {
    el: card, render,
    attachDeliverables(helper) {
      deliverables = helper;
      if (last) render(...last);
    },
    repaint() { if (last) render(...last); },
    invalidateEvidence() {
      if (!last || last[0].kind !== 'board') return false;
      const view = last[0];
      if (!view.workEvidence && !view.progressEvidence) return false;
      last = [{ ...view, workEvidence: undefined, progressEvidence: undefined }, last[1]];
      if (!card.open || !bodyRenderedForLast) {
        bodyRenderedForLast = false;
        return true;
      }
      for (const workers of content.querySelectorAll('.coordinator-progress-workers')) workers.remove();
      for (const badge of content.querySelectorAll('.coordinator-progress-task-stalled, .coordinator-progress-task-orphaned')) badge.remove();
      for (const row of content.querySelectorAll<HTMLElement>('.coordinator-progress-task[data-stalled], .coordinator-progress-task[data-orphaned], .coordinator-progress-task[data-live]')) {
        delete row.dataset.stalled;
        delete row.dataset.orphaned;
        delete row.dataset.live;
      }
      const coverage = content.querySelector('.coordinator-progress-evidence-scope');
      if (coverage) coverage.textContent = t('projectCoordination.graph.assignmentsUnavailable');
      return true;
    },
  };
}
