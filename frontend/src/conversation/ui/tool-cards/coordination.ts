/**
 * Purpose-built presenters for the Coordinator's project tools: delegation,
 * task board, review/merge, waiting on Workers, assignment reads, reports,
 * finish/cancel, conversation control and project messages.
 * Every word comes from `context.t`; every name of project work goes through
 * the work directory, so a card shows task titles and keeps IDs in its
 * debug-only technical details; model-authored text goes through
 * `context.freeText`. Entry point: COORDINATION_TOOL_PRESENTERS.
 */
import type { I18nKey, I18nParamsFor } from '../../../i18n';

/** A key whose copy takes no parameters, so a table can hold it. */
type PlainKey = { [K in I18nKey]: [I18nParamsFor<K>] extends [never] ? K : never }[I18nKey];

import type {
  ToolChip, ToolChipTone, ToolDebugField, ToolPresenter, ToolPresenterContext, ToolSummary,
} from './contracts';
import { genericFieldsHtml, readableKey } from './generic';
import {
  checkRowHtml, chipHtml, disclosureHtml, escape, fieldHtml, leadHtml, listHtml,
  openConversationHtml, sectionHtml, proseHtml, verdictHtml, type MarkKind,
} from './markup';
import { CHECKLIST_ICONS } from '../checklist-card/items';
import { count, isRecord, list, record, text, type ToolView, type UnknownRecord } from './values';

type Labelled = readonly [PlainKey, ToolChipTone];

const EXECUTION_STATUS: Readonly<Record<string, Labelled>> = Object.freeze({
  queued: ['toolCard.status.queued', 'muted'],
  starting: ['toolCard.status.starting', 'info'],
  running: ['toolCard.status.running', 'info'],
  completed: ['toolCard.status.completed', 'ok'],
  failed: ['toolCard.status.failed', 'err'],
  failed_to_start: ['toolCard.status.failedToStart', 'err'],
  cancelled: ['toolCard.status.cancelled', 'muted'],
  interrupted: ['toolCard.status.interrupted', 'warn'],
  held: ['toolCard.status.held', 'warn'],
});

const DELIVERY_STATUS: Readonly<Record<string, Labelled>> = Object.freeze({
  working: ['toolCard.delivery.working', 'muted'],
  pending: ['toolCard.delivery.pending', 'info'],
  delivered: ['toolCard.delivery.delivered', 'ok'],
  blocked: ['toolCard.delivery.blocked', 'err'],
  held: ['toolCard.delivery.held', 'warn'],
});

const VERDICTS: Readonly<Record<string, Labelled>> = Object.freeze({
  accept: ['toolCard.review.accept', 'ok'],
  rework: ['toolCard.review.rework', 'warn'],
  reject: ['toolCard.review.reject', 'err'],
});

const REVIEW_TITLES: Readonly<Record<string, PlainKey>> = Object.freeze({
  accept: 'toolCard.review.titleAccept',
  rework: 'toolCard.review.titleRework',
  reject: 'toolCard.review.titleReject',
});

const CHECK_MARKS: Readonly<Record<string, readonly [MarkKind, PlainKey]>> = Object.freeze({
  met: ['met', 'toolCard.check.met'],
  unmet: ['unmet', 'toolCard.check.unmet'],
  unknown: ['unknown', 'toolCard.check.unknown'],
});

const REPORT_KINDS: Readonly<Record<string, Labelled>> = Object.freeze({
  progress: ['toolCard.report.progress', 'info'],
  decision: ['toolCard.report.decision', 'warn'],
  blocked: ['toolCard.report.blocked', 'err'],
  delivery: ['toolCard.report.delivery', 'ok'],
});

const FINISH_OUTCOMES: Readonly<Record<string, Labelled>> = Object.freeze({
  complete: ['toolCard.finish.complete', 'ok'],
  needs_user: ['toolCard.finish.needsUser', 'warn'],
});

const CONTROL_ACTIONS: Readonly<Record<string, PlainKey>> = Object.freeze({
  continue: 'toolCard.control.continue',
  checkpoint_resume: 'toolCard.control.checkpointResume',
  regenerate: 'toolCard.control.regenerate',
  stop: 'toolCard.control.stop',
  hold: 'toolCard.control.hold',
  resume: 'toolCard.control.resume',
  follow_up: 'toolCard.control.followUp',
  set_model: 'toolCard.control.setModel',
});

const MESSAGE_KINDS: Readonly<Record<string, PlainKey>> = Object.freeze({
  reference: 'toolCard.message.reference',
  consult: 'toolCard.message.consult',
  report: 'toolCard.message.report',
  question: 'toolCard.message.question',
  assign: 'toolCard.message.assign',
  steer: 'toolCard.message.steer',
});

const MESSAGE_DECISIONS: Readonly<Record<string, Labelled>> = Object.freeze({
  accepted: ['toolCard.message.accepted', 'ok'],
  rejected: ['toolCard.message.rejected', 'err'],
  deferred: ['toolCard.message.deferred', 'muted'],
  conflict: ['toolCard.message.conflict', 'warn'],
});

const TASK_STATES: Readonly<Record<string, readonly [string, PlainKey, string]>> = Object.freeze({
  completed: ['completed', 'toolCard.task.completed', CHECKLIST_ICONS.completed],
  in_progress: ['in_progress', 'toolCard.task.inProgress', CHECKLIST_ICONS.in_progress],
  pending: ['pending', 'toolCard.task.pending', CHECKLIST_ICONS.pending],
  cancelled: ['cancelled', 'toolCard.task.cancelled',
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M8 12h8"/></svg>'],
});

/** A known value's translated chip; an unknown future value shows verbatim, muted. */
function labelled(table: Readonly<Record<string, Labelled>>, value: string, t: ToolPresenterContext['t']): ToolChip | null {
  if (!value) return null;
  const entry = Object.prototype.hasOwnProperty.call(table, value) ? table[value] : null;
  return entry ? { label: t(entry[0]), tone: entry[1] } : { label: value, tone: 'muted' };
}

function chips(...values: readonly (ToolChip | null)[]): readonly ToolChip[] {
  return values.filter((value): value is ToolChip => value !== null);
}

function chipsHtml(values: readonly ToolChip[]): string {
  return values.map(chipHtml).join('');
}

function strings(value: unknown): readonly string[] {
  return list(value).map(text).filter(Boolean);
}

/** Model-authored acceptance criteria arrive as a list or as one numbered string (`1) … 2) …`). */
function acceptanceChecks(value: UnknownRecord): readonly string[] {
  for (const key of ['acceptance', 'acceptance_criteria'] as const) {
    const listed = strings(value[key]);
    if (listed.length) return listed;
    const flat = text(value[key]).trim();
    if (!flat) continue;
    const items = flat.split(/\s+(?=\d+[.)]\s)/)
      .map((item) => item.replace(/^\d+[.)]\s*/, '').trim())
      .filter(Boolean);
    return items.length ? items : [flat];
  }
  return [];
}

/** Flat assignment records carry the review decision as `review_status`. */
function reviewStatusVerdict(status: string): string {
  if (status === 'accepted' || status === 'landed') return 'accept';
  if (status === 'rejected') return 'reject';
  if (status === 'rework' || status === 'rework_requested') return 'rework';
  return status;
}

function markdownSection(context: ToolPresenterContext, label: string, source: string, open = false): string {
  return source ? disclosureHtml(label, proseHtml(context, source), open) : '';
}

/** Receipts and Worker rows name an assignment's conversation, which titles it. */
function rememberConversation(context: ToolPresenterContext, assignmentId: string, conversationId: string): void {
  if (assignmentId && conversationId) context.work.remember(assignmentId, { conversationId });
}

/** Worker rows carry `worker_conversation_id`; older snapshots used `conversation_id`. */
function workerConversationId(value: unknown): string {
  const row = record(value);
  return text(row.worker_conversation_id) || text(row.conversation_id);
}

/** Any assignment row names the task itself, even when this page never rendered its delegation. */
function rememberAssignmentRow(context: ToolPresenterContext, assignmentId: string, value: unknown): void {
  if (!assignmentId) return;
  const row = record(value);
  const title = text(row.title);
  const conversationId = workerConversationId(row);
  if (title || conversationId) context.work.remember(assignmentId, { title, conversationId });
}

/** Identifiers, revisions and commits: technical details, shown in debug mode only. */
const TECHNICAL_KEY = /(?:^|_)(?:id|ids|sha|revision|key)$|(?:Id|Ids|Sha|Revision|Key)$/;

function resultFieldsHtml(view: ToolView, context: ToolPresenterContext, omit: readonly string[]): string {
  if (!view.result) return '';
  const rest = Object.fromEntries(Object.entries(view.result)
    .filter(([key]) => !omit.includes(key) && !TECHNICAL_KEY.test(key)));
  return genericFieldsHtml(rest, context.t, context.markdown);
}

function technicalResultFields(view: ToolView): readonly ToolDebugField[] {
  return Object.entries(view.result ?? {})
    .filter(([key, value]) => TECHNICAL_KEY.test(key) && value !== null && value !== undefined && value !== '')
    .map(([key, value]) => [readableKey(key), typeof value === 'string' ? value : JSON.stringify(value)] as const);
}

/* ── delegate_project_work ─────────────────────────────────────────── */

function rememberDelegation(view: ToolView, context: ToolPresenterContext): void {
  const result = view.result ?? {};
  const assignmentId = text(result.assignment_id);
  if (!assignmentId) return;
  context.work.remember(assignmentId, {
    title: text(view.args.title),
    acceptance: acceptanceChecks(view.args),
    conversationId: workerConversationId(result),
  });
}

const delegate: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.delegate.title'),
  summary(view, context) {
    rememberDelegation(view, context);
    const status = text(view.result?.status) || text(view.result?.dispatch);
    return { text: text(view.args.title), chips: chips(labelled(EXECUTION_STATUS, status, context.t)) };
  },
  body(view, context) {
    rememberDelegation(view, context);
    const { t } = context;
    const result = view.result ?? {};
    const status = labelled(EXECUTION_STATUS, text(result.status) || text(result.dispatch), t);
    const acceptance = acceptanceChecks(view.args)
      .map((check) => checkRowHtml('unknown', t('toolCard.check.notReviewed'), escape(check)));
    const reworkOf = record(view.args.rework_of);
    const reworkTitle = text(reworkOf.assignmentId) ? context.work.taskTitle(text(reworkOf.assignmentId)) : '';
    const dependencies = list(view.args.dependencies)
      .map((item) => context.work.taskTitle(typeof item === 'string' ? item : text(record(item).assignmentId)))
      .filter(Boolean);
    return [
      fieldHtml(t('toolCard.field.task'), `<strong>${escape(text(view.args.title))}</strong>`),
      fieldHtml(t('toolCard.field.startStatus'), status ? chipHtml(status) : ''),
      fieldHtml(t('toolCard.field.reworkOf'), escape(reworkTitle)),
      fieldHtml(t('toolCard.field.dependsOn'), dependencies.map(escape).join('<br>')),
      openConversationHtml(workerConversationId(result), t('toolCard.delegate.openWorker')),
      sectionHtml(t('toolCard.delegate.acceptance'), listHtml(acceptance)),
      markdownSection(context, t('toolCard.delegate.brief'), text(view.args.brief) || text(view.args.objective)),
    ].join('');
  },
  debug: (view, { t }) => [
    [t('toolCard.debug.assignment'), text(view.result?.assignment_id)],
    [t('toolCard.debug.conversation'), workerConversationId(view.result)],
    [t('toolCard.debug.idempotencyKey'), text(view.args.idempotency_key)],
  ],
};

/* ── update_task_progress ──────────────────────────────────────────── */

/** A missing or clipped view is not evidence of an empty board. */
function boardTasks({ args, result }: ToolView) {
  const rows = args.read ? result?.tasks : args.tasks;
  if (Array.isArray(rows)) return rows.filter(isRecord);
}

const taskBoard: ToolPresenter = {
  title: ({ args }, { t }) => t(args.read ? 'coordinatorProgress.title' : 'toolCard.board.title'),
  summary(view, { t }) {
    const tasks = boardTasks(view);
    if (!tasks) return { text: '' };
    if (record(view.args.read).title) return { text: text(tasks[0]?.title) };
    const done = tasks.filter((task) => task.status === 'completed').length;
    const active = tasks.filter((task) => task.status === 'in_progress').length;
    return {
      text: tasks.length ? t('toolCard.board.progress', { done, total: tasks.length }) : t('toolCard.board.empty'),
      chips: active ? [{ label: t('toolCard.board.active', { n: active }), tone: 'info' }] : [],
    };
  },
  body(view, context) {
    const { t } = context;
    const tasks = boardTasks(view);
    const rows = tasks?.map((task) => {
      const state = TASK_STATES[text(task.status)] ?? TASK_STATES.pending;
      const due = text(task.due), progress = text(task.progress);
      const label = escape(t(state[1]));
      return `<div class="ptool-todo-item ptool-todo-${state[0] === 'cancelled' ? 'pending ptool-coord-task-cancelled' : state[0]}">`
        + `<span class="ptool-todo-mark" role="img" aria-label="${label}" title="${label}">${state[2]}</span>`
        + `<span class="ptool-todo-text"><span class="ptool-coord-task-title">${escape(text(task.title))}</span>`
        + (due ? `<span class="ptool-coord-due">${escape(t('toolCard.board.due', { due }))}</span>` : '')
        + (progress ? `<span class="ptool-coord-progress">${escape(progress)}</span>` : '') + '</span></div>';
    }).join('');
    const sentence = text(view.args.read ? view.result?.summary : view.args.summary);
    return (sentence ? `<div class="ptool-coord-lead">${proseHtml(context, sentence, true)}</div>` : '')
      + (rows ? `<div class="ptool-todo-list ptool-coord-board">${rows}</div>` : '');
  },
  debug: (view, { t }) => [[t('toolCard.debug.revision'), String(count(view.result?.revision) ?? '')]],
};

/* ── review_project_work ───────────────────────────────────────────── */

function deliveryStatus(view: ToolView): string {
  if (view.result?.canonical_delivery === true) return 'delivered';
  return text(record(view.result?.delivery).status);
}

function reviewDecision(view: ToolView): string {
  return text(view.args.decision) || text(view.result?.decision);
}

function reviewAssignment(view: ToolView): string {
  return text(view.args.assignment_id) || text(view.result?.assignment_id);
}

/**
 * What the review did to the code, from the delivery state and the decision
 * together: a reject or rework of a result that was already merged records a
 * judgment and undoes nothing.
 */
type ReviewOutcome = 'merged' | 'mergedEarlier' | 'merging' | 'held' | 'noMerge' | 'notMerged' | 'pending';

function reviewOutcome(view: ToolView): ReviewOutcome {
  const decision = reviewDecision(view);
  const delivery = deliveryStatus(view);
  if (decision === 'rework' || decision === 'reject') return delivery === 'delivered' ? 'mergedEarlier' : 'notMerged';
  if (decision !== 'accept') return 'pending';
  if (delivery === 'delivered') return 'merged';
  if (delivery === 'blocked' || delivery === 'held') return 'held';
  return text(view.args.checkpoint_sha) || text(view.result?.checkpoint_sha) ? 'merging' : 'noMerge';
}

function reviewVerdictLine(view: ToolView, context: ToolPresenterContext): string {
  const { t } = context;
  const decision = reviewDecision(view);
  switch (reviewOutcome(view)) {
    case 'merged': return t('toolCard.review.verdictMerged');
    case 'mergedEarlier': return decision === 'reject'
      ? t('toolCard.review.verdictMergedEarlierReject') : t('toolCard.review.verdictMergedEarlierRework');
    case 'merging': return t('toolCard.review.verdictMerging');
    case 'held': {
      const reason = text(record(view.result?.delivery).reason);
      return reason ? t('toolCard.review.verdictHeldReason', { reason }) : t('toolCard.review.verdictHeld');
    }
    case 'noMerge': return t('toolCard.review.verdictNoMerge');
    case 'notMerged': return decision === 'reject'
      ? t('toolCard.review.verdictNotMergedReject') : t('toolCard.review.verdictNotMergedRework');
    case 'pending': return '';
  }
}

function reviewExplanation(view: ToolView, context: ToolPresenterContext): string {
  const { t } = context;
  switch (reviewOutcome(view)) {
    case 'merged': return t('toolCard.review.explainMerged');
    case 'mergedEarlier': return t('toolCard.review.explainRecorded');
    case 'merging': return t('toolCard.review.explainMerging');
    case 'held': return t('toolCard.review.explainHeld');
    case 'noMerge': return t('toolCard.review.explainNoMerge');
    case 'notMerged': return reviewDecision(view) === 'reject'
      ? t('toolCard.review.explainReject') : t('toolCard.review.explainRework');
    case 'pending': return t('toolCard.review.explainPending');
  }
}

interface ReviewCheck { readonly check: number; readonly verdict: string; readonly evidence: string }

function reviewChecks(view: ToolView): readonly ReviewCheck[] {
  return list(view.args.acceptance_results).filter(isRecord).map((item, index) => ({
    check: count(item.check) ?? index + 1, verdict: text(item.verdict) || 'unknown', evidence: text(item.evidence),
  }));
}

function checkCounts(view: ToolView): { met: number; total: number } | null {
  const counts = record(view.result?.acceptance_counts);
  const met = count(counts.met);
  if (met !== null) return { met, total: met + (count(counts.unmet) ?? 0) + (count(counts.unknown) ?? 0) };
  const checks = reviewChecks(view);
  return checks.length ? { met: checks.filter((check) => check.verdict === 'met').length, total: checks.length } : null;
}

/** The code's state in one chip; the decision itself is in the title. */
function mergeChip(view: ToolView, context: ToolPresenterContext): ToolChip | null {
  const { t } = context;
  switch (reviewOutcome(view)) {
    case 'merged': return { label: t('toolCard.delivery.delivered'), tone: 'ok' };
    case 'mergedEarlier': return { label: t('toolCard.delivery.deliveredEarlier'), tone: 'muted' };
    case 'merging': return { label: t('toolCard.delivery.pending'), tone: 'info' };
    case 'held': return labelled(DELIVERY_STATUS, deliveryStatus(view), t);
    default: return null;
  }
}

function rememberReview(view: ToolView, context: ToolPresenterContext): void {
  rememberAssignmentRow(context, reviewAssignment(view), view.result);
}

/** `review_project_work(action="inspect")` reads the assignment record instead of recording a decision. */
function reviewInspectsAssignment(view: ToolView): boolean {
  return text(view.args.action) === 'inspect';
}

const review: ToolPresenter = {
  title(view, context) {
    if (reviewInspectsAssignment(view)) return assignmentRead.title(view, context);
    const decision = reviewDecision(view);
    return Object.prototype.hasOwnProperty.call(REVIEW_TITLES, decision) ? context.t(REVIEW_TITLES[decision]) : context.t('toolCard.review.title');
  },
  summary(view, context) {
    if (reviewInspectsAssignment(view)) return assignmentRead.summary(view, context);
    const { t } = context;
    rememberReview(view, context);
    const counts = checkCounts(view);
    return {
      text: context.work.taskTitle(reviewAssignment(view)),
      chips: chips(
        counts ? { label: t('toolCard.review.checksMet', counts), tone: counts.met === counts.total ? 'ok' : 'warn' } : null,
        mergeChip(view, context),
      ),
    };
  },
  body(view, context) {
    if (reviewInspectsAssignment(view)) return assignmentRead.body(view, context);
    const { t } = context;
    rememberReview(view, context);
    const assignmentId = reviewAssignment(view);
    const criteria = context.work.acceptance(assignmentId);
    const rows = reviewChecks(view).map(({ check, verdict, evidence }) => {
      const [kind, label] = CHECK_MARKS[verdict] ?? CHECK_MARKS.unknown;
      const criterion = criteria[check - 1] || t('toolCard.review.checkNumber', { n: check });
      return checkRowHtml(kind, t(label), escape(criterion), proseHtml(context, evidence, true));
    });
    return [
      verdictHtml(reviewVerdictLine(view, context)),
      leadHtml(reviewExplanation(view, context)),
      fieldHtml(t('toolCard.field.task'), escape(context.work.taskTitle(assignmentId))),
      sectionHtml(t('toolCard.review.checks'), listHtml(rows)),
      markdownSection(context, t('toolCard.review.note'), text(view.args.note), true),
    ].join('');
  },
  failure: (view, { t }) => (text(view.result?.code) === 'result_revision_changed'
    ? t('toolCard.review.refusedResultChanged') : ''),
  debug: (view, { t }) => [
    [t('toolCard.debug.assignment'), text(view.args.assignment_id) || text(view.result?.assignment_id)],
    [t('toolCard.debug.checkpoint'), text(view.args.checkpoint_sha) || text(view.result?.checkpoint_sha)],
    [t('toolCard.debug.resultRevision'), String(count(view.args.result_revision) ?? count(view.result?.result_revision) ?? '')],
    [t('toolCard.debug.grantRevision'), String(count(view.result?.grant_revision) ?? '')],
  ],
};

/* ── poll (Coordinator Workers) ───────────────────────────────────── */

const FINISHED_EXECUTION = new Set(['completed', 'failed', 'failed_to_start', 'cancelled', 'interrupted', 'truncated', 'superseded']);
const WAITING_EXECUTION = new Set(['queued', 'starting', 'pending']);

function polledWorkers(view: ToolView): readonly UnknownRecord[] {
  return list(view.result?.workers).filter(isRecord);
}

function polledIds(view: ToolView): readonly string[] {
  return [...new Set([
    ...['id', 'command_id', 'agent_id', 'task_id'].map((key) => text(view.args[key])).filter(Boolean),
    ...strings(view.args.ids), ...strings(view.args.agent_ids), ...strings(view.args.assignment_ids),
  ])];
}

/** Current Coordinator waits return newly settled rows separately from pending IDs.
 * Older snapshots and startup/refusal responses have only `workers`. */
function pendingWorkers(view: ToolView): {
  complete: boolean; running: readonly string[]; delivering: readonly string[];
  unchanged: readonly string[]; held: readonly string[];
} | null {
  if (!view.result || !Object.prototype.hasOwnProperty.call(view.result, 'pending')) return null;
  const raw = view.result.pending;
  const pending = record(raw);
  const seen = new Set(polledWorkers(view).map((worker) => text(worker.assignment_id)).filter(Boolean));
  const take = (value: unknown) => strings(value).filter((id) => {
    if (seen.has(id)) return false;
    seen.add(id); return true;
  });
  return { complete: isRecord(raw) && Array.isArray(pending.running) && Array.isArray(pending.delivering),
    running: take(pending.running), delivering: take(pending.delivering),
    unchanged: take(view.result.unchanged), held: take(view.result.held) };
}

/** Every Worker row names the task and its conversation; learned from the collapsed row, before any card opens. */
function rememberWorkers(view: ToolView, context: ToolPresenterContext): void {
  for (const worker of polledWorkers(view)) {
    rememberAssignmentRow(context, text(worker.assignment_id), worker);
  }
}

function workerTitle(worker: UnknownRecord, context: ToolPresenterContext): string {
  const assignmentId = text(worker.assignment_id);
  rememberAssignmentRow(context, assignmentId, worker);
  return context.work.taskTitle(assignmentId, workerConversationId(worker));
}

const pollWorkers: ToolPresenter = {
  applies(view, context) {
    const source = text(view.meta.source);
    if (source && source !== 'Coordinator') return false;
    const ids = polledIds(view);
    // Review loops and background commands have their own poll result shapes.
    if (ids.some((id) => id.startsWith('review-loop-') || id.startsWith('bg_'))) return false;
    // Do not swallow non-worker diagnostics merely because the caller was a
    // Coordinator. A partial/lazy result is uncertain rather than empty.
    if (!view.partial && view.resultText && !view.result) return false;
    if (!view.partial && view.result
        && !Object.prototype.hasOwnProperty.call(view.result, 'workers')
        && !Object.prototype.hasOwnProperty.call(view.result, 'pending')) return false;
    if (source === 'Coordinator' || polledWorkers(view).length) return true;
    return ids.length > 0 && ids.every((id) => context.work.knows(id));
  },
  title: (_view, { t }) => t('toolCard.poll.title'),
  summary(view, context) {
    const { t } = context;
    rememberWorkers(view, context);
    const workers = polledWorkers(view);
    const pending = pendingWorkers(view);
    const chips: ToolChip[] = text(view.result?.wait) === 'pending_input'
      ? [{ label: t('toolCard.poll.newInput'), tone: 'info' }] : [];
    if (pending?.held.length || workers.some((worker) => text(worker.status) === 'held')) {
      chips.push({ label: t('toolCard.status.held'), tone: 'warn' });
    }
    if (view.partial || (pending && (!pending.complete || !Array.isArray(view.result?.workers)))) {
      chips.push({ label: t('toolCard.check.unknown'), tone: 'warn' });
      return { text: '', chips };
    }
    if (pending) {
      // These IDs are pending execution or publication, not necessarily running.
      const waiting = pending.running.length + pending.delivering.length;
      return { text: waiting ? t('toolCard.poll.waitingFor', { n: waiting }) : '', chips };
    }
    if (!workers.length) {
      const ids = polledIds(view);
      const settled = view.status === 'done' || view.status === 'completed';
      return { text: !settled && ids.length ? t('toolCard.poll.waitingFor', { n: ids.length }) : '', chips };
    }
    // Historical snapshots can count only explicitly running and terminal rows;
    // queued, held and unknown states do not prove an execution has finished.
    if (workers.some((worker) => text(worker.status) !== 'running' && !FINISHED_EXECUTION.has(text(worker.status)))) {
      return { text: '', chips };
    }
    const running = workers.filter((worker) => text(worker.status) === 'running').length;
    return { text: t('toolCard.poll.counts', { done: workers.length - running, running }), chips };
  },
  body(view, context) {
    const { t } = context;
    const workers = polledWorkers(view);
    const finished = workers.filter((worker) => FINISHED_EXECUTION.has(text(worker.status))).map((worker) => {
      const status = labelled(EXECUTION_STATUS, text(worker.status), t);
      const delivery = labelled(DELIVERY_STATUS, worker.canonical_delivery === true ? 'delivered' : text(record(worker.delivery).status), t);
      // Rounds stored before 2026-11-18 carry the cut `result_excerpt`.
      const excerpt = text(worker.result ?? worker.result_excerpt);
      return `<li class="ptool-coord-worker"><span class="ptool-coord-worker-title">${escape(workerTitle(worker, context))}</span>${chipsHtml(chips(status, delivery))}`
        + `${markdownSection(context, t('toolCard.poll.result'), excerpt)}</li>`;
    });
    const row = (worker: UnknownRecord) => {
      const status = labelled(EXECUTION_STATUS, text(worker.status), t);
      return `<li class="ptool-coord-worker"><span class="ptool-coord-worker-title">${escape(workerTitle(worker, context))}</span>${status ? chipHtml(status) : ''}</li>`;
    };
    const running = workers.filter((worker) => text(worker.status) === 'running').map(row);
    const waited = workers.filter((worker) => WAITING_EXECUTION.has(text(worker.status))).map(row);
    const held = workers.filter((worker) => text(worker.status) === 'held').map(row);
    const other = workers.filter((worker) => {
      const status = text(worker.status);
      return status !== 'running' && status !== 'held' && !WAITING_EXECUTION.has(status) && !FINISHED_EXECUTION.has(status);
    }).map(row);
    const pending = pendingWorkers(view);
    const byId = (id: string, status: ToolChip | null = null) =>
      `<li class="ptool-coord-worker"><span class="ptool-coord-worker-title">${escape(context.work.taskTitle(id))}</span>${status ? chipHtml(status) : ''}</li>`;
    // A pending execution ID may be queued, starting, or unread. Delivery IDs
    // have completed execution but are not canonical yet; never call them running.
    waited.push(...(pending?.running ?? []).map((id) => byId(id)));
    const delivering = (pending?.delivering ?? []).map((id) => byId(id, labelled(DELIVERY_STATUS, 'pending', t)));
    held.push(...(pending?.held ?? []).map((id) => byId(id, labelled(EXECUTION_STATUS, 'held', t))));
    other.push(...(pending?.unchanged ?? []).map((id) => byId(id)));
    const settled = view.status === 'done' || view.status === 'completed';
    if (!workers.length && !pending && !view.partial && !settled) waited.push(...polledIds(view).map((id) => byId(id)));
    const incomplete = pending && (!pending.complete || !Array.isArray(view.result?.workers));
    const explicitRunning = !view.partial && !pending && workers.length > 0
      && workers.every((worker) => text(worker.status) === 'running');
    const inputs = list(view.result?.waiting).filter(isRecord).map((input) => `<li>${escape(text(input.preview))}</li>`);
    return [
      text(view.result?.wait) === 'pending_input' && explicitRunning ? leadHtml(t('toolCard.poll.explainInput')) : '',
      view.partial ? leadHtml(t('toolCard.assignment.partial')) : '',
      incomplete ? fieldHtml(t('toolCard.field.status'), escape(t('toolCard.check.unknown'))) : '',
      inputs.length ? `<ul class="ptool-coord-quotes">${inputs.join('')}</ul>` : '',
      sectionHtml(t('toolCard.poll.finished', { n: finished.length }), listHtml(finished, 'ptool-coord-workers')),
      sectionHtml(t('toolCard.poll.running', { n: running.length }), listHtml(running, 'ptool-coord-workers')),
      sectionHtml(t('toolCard.poll.waitedOn', { n: waited.length }), listHtml(waited, 'ptool-coord-workers')),
      sectionHtml(t('toolCard.delivery.pending'), listHtml(delivering, 'ptool-coord-workers')),
      sectionHtml(t('toolCard.status.held'), listHtml(held, 'ptool-coord-workers')),
      sectionHtml(t('toolCard.field.task'), listHtml(other, 'ptool-coord-workers')),
    ].join('');
  },
  debug: (view, { t }) => polledIds(view).map((id) => [t('toolCard.debug.assignment'), id] as const),
};

/* ── get_project_assignment ───────────────────────────────────────── */

function rememberAssignmentRead(view: ToolView, context: ToolPresenterContext): string {
  const value = view.result ?? {};
  const assignmentId = text(view.args.assignment_id) || text(value.assignment_id) || text(value.assignmentId);
  rememberAssignmentRow(context, assignmentId, value);
  const request = record(value.request);
  rememberConversation(context, assignmentId, text(request.recipientId) || workerConversationId(value));
  const acceptance = acceptanceChecks(request).length
    ? acceptanceChecks(request)
    : acceptanceChecks(value);
  if (acceptance.length) context.work.remember(assignmentId, { acceptance });
  return assignmentId;
}

const assignmentRead: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.assignment.title'),
  summary: (view, context) => ({ text: context.work.taskTitle(rememberAssignmentRead(view, context)) }),
  body(view, context) {
    const { t } = context;
    const assignmentId = rememberAssignmentRead(view, context);
    const value = view.result ?? {};
    const request = record(value.request);
    const acceptance = acceptanceChecks(request).length
      ? acceptanceChecks(request)
      : acceptanceChecks(value);
    const execution = record(value.execution);
    const status = labelled(EXECUTION_STATUS, text(execution.status) || text(value.status), t);
    const review = record(value.review);
    const verdict = labelled(VERDICTS,
      text(review.decision) || reviewStatusVerdict(text(value.review_status)), t);
    const checks = (acceptance.length ? acceptance : context.work.acceptance(assignmentId))
      .map((check) => checkRowHtml('unknown', t('toolCard.check.notReviewed'), escape(check)));
    return [
      leadHtml(t('toolCard.assignment.explain')),
      fieldHtml(t('toolCard.field.task'), `<strong>${escape(context.work.taskTitle(assignmentId))}</strong>`),
      fieldHtml(t('toolCard.field.status'), status ? chipHtml(status) : ''),
      fieldHtml(t('toolCard.field.verdict'), verdict ? chipHtml(verdict) : ''),
      view.partial ? leadHtml(t('toolCard.assignment.partial')) : '',
      sectionHtml(t('toolCard.delegate.acceptance'), listHtml(checks)),
      markdownSection(context, t('toolCard.delegate.brief'), text(request.brief) || text(value.objective)),
      markdownSection(context, t('toolCard.review.note'),
        text(review.note) || text(value.review_feedback)),
      markdownSection(context, t('toolCard.assignment.result'),
        text(record(execution.result).content) || text(value.final_answer)),
    ].join('');
  },
  debug: (view, { t }) => [[t('toolCard.debug.assignment'),
    text(view.args.assignment_id) || text(view.result?.assignment_id) || text(view.result?.assignmentId)]],
};

/* ── report_to_user ───────────────────────────────────────────────── */

const report: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.report.title'),
  summary: (view, { t }) => ({
    text: text(view.args.title),
    chips: chips(labelled(REPORT_KINDS, text(view.args.kind), t)),
  }),
  body(view, context) {
    const { t } = context;
    const message = text(view.args.message);
    return [
      fieldHtml(t('toolCard.field.published'), view.result?.published === true ? escape(t('toolCard.report.published')) : ''),
      proseHtml(context, message),
    ].join('');
  },
  debug: (view, { t }) => [
    [t('toolCard.debug.turn'), text(view.result?.turnId)],
    [t('toolCard.debug.idempotencyKey'), text(view.args.idempotency_key)],
  ],
};

/* ── finish_project_request / cancel_project_work ─────────────────── */

const finish: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.finish.title'),
  summary: (view, { t }) => {
    const outcome = labelled(FINISH_OUTCOMES, text(view.args.outcome), t);
    return { text: outcome?.label ?? '', chips: [] };
  },
  body: (view, context) => [
    leadHtml(text(view.args.outcome) === 'needs_user'
      ? context.t('toolCard.finish.explainNeedsUser') : context.t('toolCard.finish.explainComplete')),
    resultFieldsHtml(view, context, ['next_step']),
  ].join(''),
  debug: (view, { t }) => [[t('toolCard.debug.turn'), text(view.args.report_turn_id)], ...technicalResultFields(view)],
};

function rememberCancel(view: ToolView, context: ToolPresenterContext): void {
  const assignmentId = text(view.args.assignment_id) || text(view.result?.assignment_id);
  rememberAssignmentRow(context, assignmentId, view.result);
}

const cancel: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.cancel.title'),
  summary(view, context) {
    rememberCancel(view, context);
    return {
      text: context.work.taskTitle(text(view.args.assignment_id)),
      chips: chips(
        labelled(EXECUTION_STATUS, view.result?.revoked === true ? 'cancelled' : text(view.result?.execution_status), context.t),
        view.result?.canonical_delivery === true ? { label: context.t('toolCard.delivery.deliveredEarlier'), tone: 'muted' } : null,
      ),
    };
  },
  body(view, context) {
    const { t } = context;
    rememberCancel(view, context);
    // Cancelling withdraws the grant; it never reverts a result that was already merged.
    const explanation = view.result?.canonical_delivery === true ? t('toolCard.cancel.explainMerged')
      : view.result?.revoked === true ? t('toolCard.cancel.explain') : '';
    return [
      leadHtml(explanation),
      fieldHtml(t('toolCard.field.task'), escape(context.work.taskTitle(text(view.args.assignment_id)))),
      fieldHtml(t('toolCard.field.status'), chipsHtml(chips(labelled(EXECUTION_STATUS, text(view.result?.execution_status), t)))),
    ].join('');
  },
  debug: (view, { t }) => [
    [t('toolCard.debug.assignment'), text(view.args.assignment_id)],
    [t('toolCard.debug.resultRevision'), String(count(view.result?.result_revision) ?? '')],
    [t('toolCard.debug.grantRevision'), String(count(view.result?.grant_revision) ?? '')],
  ],
};

/* ── control_conversation ─────────────────────────────────────────── */

function controlAction(view: ToolView, t: ToolPresenterContext['t']): string {
  const action = text(view.args.action);
  return Object.prototype.hasOwnProperty.call(CONTROL_ACTIONS, action) ? t(CONTROL_ACTIONS[action]) : action;
}

const control: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.control.title'),
  summary: (view, context) => ({
    text: [controlAction(view, context.t), context.work.conversationTitle(text(view.args.conversation_id))]
      .filter(Boolean).join(' · '),
  }),
  body(view, context) {
    const { t } = context;
    const conversationId = text(view.args.conversation_id);
    return [
      fieldHtml(t('toolCard.field.action'), escape(controlAction(view, t))),
      fieldHtml(t('toolCard.field.conversation'), escape(context.work.conversationTitle(conversationId))),
      fieldHtml(t('toolCard.field.model'), escape(text(view.args.model))),
      fieldHtml(t('toolCard.field.reason'), proseHtml(context, text(view.args.reason), true)),
      markdownSection(context, t('toolCard.control.instruction'), text(view.args.instruction), true),
      openConversationHtml(conversationId, t('toolCard.control.open')),
    ].join('');
  },
  debug: (view, { t }) => [
    [t('toolCard.debug.conversation'), text(view.args.conversation_id)],
    [t('toolCard.debug.turn'), text(view.args.turn_id)],
    [t('toolCard.debug.command'), text(view.result?.command_id)],
  ],
};

/* ── project messages ─────────────────────────────────────────────── */

function messageKind(value: unknown, t: ToolPresenterContext['t']): string {
  const kind = text(value);
  return Object.prototype.hasOwnProperty.call(MESSAGE_KINDS, kind) ? t(MESSAGE_KINDS[kind]) : kind;
}

const sendMessage: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.message.sendTitle'),
  summary(view, context) {
    const recipient = context.work.conversationTitle(text(view.args.conversation_id));
    return {
      text: recipient ? context.t('toolCard.message.to', { recipient }) : '',
      chips: [{ label: messageKind(view.args.kind || 'reference', context.t), tone: 'muted' }],
    };
  },
  body(view, context) {
    const content = text(view.args.content);
    return [
      fieldHtml(context.t('toolCard.field.recipient'), escape(context.work.conversationTitle(text(view.args.conversation_id)))),
      proseHtml(context, content),
    ].join('');
  },
  debug: (view, { t }) => [
    [t('toolCard.debug.conversation'), text(view.args.conversation_id)],
    [t('toolCard.debug.message'), text(record(view.result?.message).id)],
    [t('toolCard.debug.idempotencyKey'), text(view.args.idempotency_key)],
  ],
};

const readMessages: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.message.readTitle'),
  summary(view, { t }) {
    const direction = text(view.args.direction) === 'outgoing' ? t('toolCard.message.outgoing') : t('toolCard.message.incoming');
    const total = count(view.result?.total_messages);
    return { text: total === null ? direction : `${direction} · ${t('toolCard.message.count', { n: total })}` };
  },
  body(view, context) {
    const rows = list(view.result?.messages).filter(isRecord).map((message) => {
      const sender = context.work.conversationTitle(text(message.sender));
      const decision = labelled(MESSAGE_DECISIONS, text(message.decision), context.t);
      return `<li class="ptool-coord-message"><span class="ptool-coord-worker-title">${escape(sender)}</span>`
        + `${chipHtml({ label: messageKind(message.kind, context.t), tone: 'muted' })}${decision ? chipHtml(decision) : ''}`
        + `${proseHtml(context, text(message.content))}</li>`;
    });
    return rows.length ? listHtml(rows, 'ptool-coord-messages') : leadHtml(context.t('toolCard.message.none'));
  },
};

const considerMessage: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.message.considerTitle'),
  summary: (view, { t }) => ({ text: '', chips: chips(labelled(MESSAGE_DECISIONS, text(view.args.decision), t)) }),
  body: (view, context) => markdownSection(context, context.t('toolCard.message.note'), text(view.args.note), true),
  debug: (view, { t }) => [[t('toolCard.debug.message'), text(view.args.message_id)]],
};

/* ── Worker listing and the remaining coordination reads ──────────── */

const workers: ToolPresenter = {
  title: (_view, { t }) => t('toolCard.workers.title'),
  summary(view, context) {
    rememberWorkers(view, context);
    return { text: view.result ? context.t('toolCard.workers.count', { n: list(view.result.workers).length }) : '' };
  },
  body(view, context) {
    const rows = list(view.result?.workers).filter(isRecord).map((worker) => {
      const status = labelled(EXECUTION_STATUS, text(worker.status), context.t);
      return `<li class="ptool-coord-worker"><span class="ptool-coord-worker-title">${escape(workerTitle(worker, context))}</span>${status ? chipHtml(status) : ''}</li>`;
    });
    return rows.length ? listHtml(rows, 'ptool-coord-workers') : leadHtml(context.t('toolCard.workers.none'));
  },
};

function titledOnly(key: PlainKey, summary?: (view: ToolView, context: ToolPresenterContext) => ToolSummary): ToolPresenter {
  return {
    title: (_view, { t }) => t(key),
    summary: summary ?? (() => ({ text: '' })),
    body: (view, context) => resultFieldsHtml(view, context, ['next_step']),
    debug: technicalResultFields,
  };
}

const assignmentSummary = (view: ToolView, context: ToolPresenterContext): ToolSummary => {
  const assignmentId = text(view.args.assignment_id) || text(view.result?.assignment_id);
  rememberAssignmentRow(context, assignmentId, view.result);
  return { text: context.work.taskTitle(assignmentId) };
};

export const COORDINATION_TOOL_PRESENTERS: Readonly<Record<string, ToolPresenter>> = Object.freeze({
  delegate_project_work: delegate,
  update_task_progress: taskBoard,
  review_project_work: review,
  poll: pollWorkers,
  get_project_assignment: assignmentRead,
  report_to_user: report,
  finish_project_request: finish,
  cancel_project_work: cancel,
  control_conversation: control,
  send_project_message: sendMessage,
  get_project_messages: readMessages,
  consider_project_message: considerMessage,
  get_project_workers: workers,
  await_project_workers: titledOnly('toolCard.await.title', (view, { t }) => ({
    text: t('toolCard.poll.waitingFor', { n: strings(view.args.assignment_ids).length }),
  })),
  request_user_decision: titledOnly('toolCard.decision.title', (view) => ({ text: text(view.args.recommendation) })),
  get_conversation_status: titledOnly('toolCard.conversationStatus.title', (view, context) => ({
    text: context.work.conversationTitle(text(view.args.conversation_id)),
  })),
  create_conversation: titledOnly('toolCard.create.title', (view) => ({ text: text(view.args.title) })),
  dispatch_project_assignment: titledOnly('toolCard.dispatch.title', assignmentSummary),
});

