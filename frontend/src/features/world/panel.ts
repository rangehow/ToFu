/** The person panel beside the office (owner request 2026-11-18: the office shows progress and files, the
 * classic view the whole conversation). One header (portrait, name, a status chip from the office facts, the
 * "full conversation" switch to the classic view, close) over the brief, one calm column in this order:
 * - the decisions waiting on the owner: a lead's open questions as one compact question card (the whole
 *   question, the shared answer control with its choices, own-answer box and default, '1/N' paging,
 *   "answer in conversation") and overdue commitments;
 * - now: a lead's board (summary, done/total, its open tasks with their progress notes, folded); a Worker's
 *   assignment steps, its task, the first paragraph of its result (the rest on request) and the
 *   acceptance checks with the lead's verdicts;
 * - progress: the timeline of reports and completed tasks, newest first, by day; each opens itself;
 * - files: every file the person delivered, each opening itself, with a download link;
 * - the way to the full conversation in the classic view, the only place tool calls are shown.
 * Entry point: createPanel. Dependencies: i18n, ui factories, icons, the item model, safe text projection,
 * sprites. */
import { safeDate, safeIsoString } from '../../core/format';
import { t, type I18nKey } from '../../i18n';
import { iconHtml } from '../../icons';
import { createButton, createDisclosureSummary, createIconButton, toast } from '../../ui';
import type { ChoiceInteraction, ChoicePorts } from '../../rich-response/choices';
import { mountGuidanceAnswerFor, type GuidanceAnswerMount } from '../../rich-response/guidance-answer';
import { deliverableDayLabel, type DeliverableVisual, type LeadDeliverable } from '../lead-deliverables/model';
import type {
  CoordinatorProgressReviveRequest,
  CoordinatorProgressReviveResponse,
  CoordinatorProgressWaitKind,
} from '../../api/project-coordination.generated';
import type { CoordinatorProgressPruneResponse } from '../../api/endpoint-registry/project';
import { isRevivableWaitKind, reviveModeForWaitKind } from '../coordinator-progress-summary';
import type { Brief, BriefBoardTask, BriefCheck, BriefDecision, BriefEntry, BriefFile, TurnRef, Verdict, WorkerStep } from './brief';
import type { PersonHarness } from './model';
import { formatWageCny } from './payroll';
import { renderText } from './text';
import { worldTheme } from './skin';
import { portraitStyle } from './sprites';
import type { ProjectPaperShowcaseHandle } from '../paper/project-paper-showcase';

let createPaperShowcase: typeof import('../paper/project-paper-showcase').createProjectPaperShowcase | undefined;

export interface PanelPorts {
  close(): void;
  /** The person's whole conversation in the classic view, optionally at one Turn. */
  conversation(turn: TurnRef | null): void;
  /** Answer ports bound to this question's conversation and Turn; undefined where it cannot be answered. */
  answerPorts(decision: BriefDecision): ChoicePorts | undefined;
  /** Opens the lead's conversation at this question with the composer replying to it. */
  answerInChat(decision: BriefDecision): void;
  /** The owner answered this question from the card. */
  answered(decision: BriefDecision): void;
  /** Show a deliverable itself: a report or work report as its card, a file in the file viewer. */
  open(item: LeadDeliverable): void;
  /** The download address of a published file. */
  downloadUrl(artifactId: string): string;
  /** Read the next older page of the timeline; retry a failed read. */
  more(): void;
  /** The owner asked again after the journal's read failed. */
  retry(): void;
  /** Stop a first-page read that has not yet answered. */
  cancel(): void;
  /** Settles a non-blocking question on its stated default without sending the lead anything; rejects on failure. */
  confirmDefault(decision: BriefDecision): Promise<void>;
  /** 1-click revive / readiness-probe wake for actionable or recheckable pending board rows. */
  reviveBoard?(request: CoordinatorProgressReviveRequest): Promise<CoordinatorProgressReviveResponse | void>;
  /** 1-click archive of terminal external-boundary (`unavailable: true`) rows into Task history. */
  archiveLimits?(projectPath: string): Promise<CoordinatorProgressPruneResponse | void>;
  /** Open the unified Attention Center Inbox focused on a specific board task or decision. */
  openAttentionItem?(target: {
    taskKey?: string;
    guidanceId?: string;
    conversationId?: string;
    tab?: 'action' | 'leads' | 'failures' | 'queues' | 'updates';
  }): void;
  /** Switch the docked person view between calm Brief and live in-office Session chat. */
  setViewMode?(mode: 'brief' | 'chat'): void;
  /** Open the Company Payroll Ledger drawer. */
  openPayroll?(): void;
  /** Open the Owner Command Desk drawer (Inbox / Submissions / All Sessions / Harness / Files). */
  openDesk?(tab?: 'inbox' | 'submissions' | 'sessions' | 'harness' | 'files'): void;
  /** Open Project Brain overlay for the active project conversation. */
  openProjectBrain?(): void;
  /** Toggle the debug inspector overlay while in docked chat mode. */
  toggleDebug?(): void;
  /** Toggle wide docked column mode. */
  toggleWide?(): void;
}
export type StatusTone = 'decision' | 'exception' | 'working' | 'waiting' | 'idle';
export interface PanelIdentity {
  team: string;
  color: string;
  state: string;
  tone: StatusTone;
  wageCny?: number;
  cacheSavingsCny?: number;
  primaryModel?: string;
  harness?: PersonHarness;
  isProject?: boolean;
  queueDepth?: number;
  failedWorkers?: number;
  dirtyCheckout?: boolean;
}
export interface CustomHeaderSpec {
  id: string;
  title: string;
  subtitle: string;
  icon: string;
  color?: string;
  wageCny?: number;
  kind: 'chat' | 'payroll' | 'desk';
  showProjectBrain?: boolean;
}

const DELIVERY_STATE_KEYS = {
  delivered: 'toolCard.delivery.delivered',
  published: 'toolCard.report.published',
  pending: 'toolCard.delivery.pending',
  working: 'toolCard.delivery.working',
  blocked: 'toolCard.delivery.blocked',
  held: 'toolCard.delivery.held',
} as const satisfies Record<string, I18nKey>;

function localizedDeliveryState(state: string): string {
  const clean = state.trim().toLowerCase();
  if (Object.prototype.hasOwnProperty.call(DELIVERY_STATE_KEYS, clean)) {
    return t(DELIVERY_STATE_KEYS[clean as keyof typeof DELIVERY_STATE_KEYS]);
  }
  return state;
}

const VERDICT_ICON: Record<Verdict, string> = { met: '✓', unmet: '✕', unknown: '?', unreviewed: '○' };
const VERDICT_KEYS = {
  met: 'world.brief.check.met', unmet: 'world.brief.check.unmet', unknown: 'world.brief.check.unknown', unreviewed: 'world.brief.check.unreviewed',
} as const satisfies Record<Verdict, I18nKey>;
const STEP_KEYS = {
  assigned: 'world.brief.step.assigned', working: 'world.brief.step.working', reported: 'world.brief.step.reported',
  reviewed: 'world.brief.step.reviewed', merged: 'world.brief.step.merged',
} as const satisfies Record<WorkerStep, I18nKey>;
const REVIEW_KEYS = {
  accept: 'world.brief.review.accept', rework: 'world.brief.review.rework', reject: 'world.brief.review.reject',
} as const satisfies Record<'accept' | 'rework' | 'reject', I18nKey>;
const GLYPHS: Readonly<Record<DeliverableVisual, string>> = {
  delivery: 'checkCircle', progress: 'chart', decision: 'messageCircle', blocked: 'alertTriangle', report: 'inbox',
  deck: 'slides', video: 'film', audio: 'volume', pdf: 'file', sheet: 'fileSheet', image: 'image', document: 'file', file: 'fileCode', merge: 'gitMerge',
  completion: 'checkCircle',
};
/** The tone a timeline entry's dot and label take. */
const TONE: Readonly<Record<DeliverableVisual, 'good' | 'info' | 'bad' | 'warn'>> = {
  delivery: 'good', completion: 'good', merge: 'good', progress: 'info', report: 'info', decision: 'warn', blocked: 'bad',
  deck: 'info', video: 'info', audio: 'info', pdf: 'info', sheet: 'info', image: 'info', document: 'info', file: 'info',
};

function el<K extends keyof HTMLElementTagNameMap>(tag: K, className: string, parent?: HTMLElement): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  parent?.append(node);
  return node;
}

export function ago(at: number, now: number): string {
  const minutes = Math.max(0, Math.floor((now - at) / 60_000));
  if (minutes < 1) return t('world.ago.now');
  if (minutes < 60) return t('world.ago.minutes', { count: minutes });
  const hours = Math.floor(minutes / 60);
  return hours < 48 ? t('world.ago.hours', { count: hours }) : t('world.ago.days', { count: Math.floor(hours / 24) });
}

function glyph(name: string): HTMLElement {
  const holder = document.createElement('span');
  holder.className = 'w-glyph';
  holder.setAttribute('aria-hidden', 'true');
  holder.innerHTML = iconHtml(name);
  return holder;
}

const locale = () => document.documentElement.lang || undefined;
const clock = (at: number) => {
  const date = safeDate(at);
  return date ? new Intl.DateTimeFormat(locale(), { hour: '2-digit', minute: '2-digit' }).format(date) : '';
};
const safeDayStart = (at: number): number => {
  const date = safeDate(at);
  return date ? date.setHours(0, 0, 0, 0) : 0;
};

/** A report's opening paragraph as plain text: the timeline shows its gist, the card opens the rest. */
function gist(markdown: string): string {
  const opening = markdown.trim().split(/\n\s*\n/)[0] || '';
  return opening.replace(/^#+\s*/gm, '').replace(/^\s*[-*]\s+/gm, '').replace(/(\*\*|__|`)/g, '').replace(/\s+/g, ' ').trim();
}

function size(bytes: number): string {
  if (!bytes) return '';
  const format = new Intl.NumberFormat(locale(), { maximumFractionDigits: 1 });
  return bytes < 1024 * 1024 ? `${format.format(Math.max(1, Math.round(bytes / 1024)))} KB` : `${format.format(bytes / (1024 * 1024))} MB`;
}

function kindLabel(item: LeadDeliverable): string {
  if (item.kind === 'report' && item.reportKind) return t(`leadDeliverables.reportKind.${item.reportKind}` as const);
  return t(`leadDeliverables.kind.${item.kind}` as const);
}

export function createPanel(ports: PanelPorts) {
  const head = el('header', 'w-panel-head');
  head.hidden = true;
  head.setAttribute('role', 'region');
  const portrait = el('span', 'w-portrait', head);
  portrait.setAttribute('aria-hidden', 'true');
  const customIcon = el('span', 'w-panel-custom-icon', head);
  customIcon.setAttribute('aria-hidden', 'true');
  customIcon.hidden = true;
  const titles = el('div', 'w-panel-titles', head);
  const name = el('h2', '', titles);
  name.id = 'w-panel-name';
  head.setAttribute('aria-labelledby', name.id);
  const line = el('p', 'w-panel-line', titles);
  const status = el('span', 'w-status', line);
  const team = el('span', 'w-panel-team', line);
  const opsBadges = el('span', 'w-panel-ops-badges', line);
  opsBadges.hidden = true;
  const wagePill = el('button', 'w-wage-pill', line);
  wagePill.type = 'button';
  wagePill.hidden = true;
  wagePill.title = t('world.hud.payrollHint');
  wagePill.addEventListener('click', () => ports.openPayroll?.());

  const actions = el('div', 'w-panel-actions', head);

  // Segmented [Brief | Session] switch for office people when docked chat is enabled
  const modeSwitch = el('div', 'w-mode-switch', actions);
  modeSwitch.setAttribute('role', 'tablist');
  modeSwitch.hidden = true;
  const makeModeBtn = (mode: 'brief' | 'chat', labelKey: 'world.panel.modeBrief' | 'world.panel.modeChat') => {
    const btn = el('button', 'w-mode-btn', modeSwitch);
    btn.type = 'button';
    btn.setAttribute('role', 'tab');
    btn.dataset.mode = mode;
    btn.textContent = t(labelKey);
    btn.addEventListener('click', () => ports.setViewMode?.(mode));
    return btn;
  };
  const briefTabBtn = makeModeBtn('brief', 'world.panel.modeBrief');
  const chatTabBtn = makeModeBtn('chat', 'world.panel.modeChat');

  const deskBackBtn = createIconButton({
    icon: glyph('inbox'),
    label: t('world.hud.sessions'),
    size: 'sm',
    onClick: () => ports.openDesk?.('sessions'),
  });
  deskBackBtn.classList.add('w-panel-tool');
  deskBackBtn.hidden = true;

  const brainBtn = createIconButton({
    icon: glyph('brain'),
    label: t('world.panel.projectBrain'),
    size: 'sm',
    onClick: () => ports.openProjectBrain?.(),
  });
  brainBtn.classList.add('w-panel-tool');
  brainBtn.hidden = true;

  const debugBtn = createIconButton({
    icon: glyph('terminal'),
    label: t('world.panel.debug'),
    size: 'sm',
    onClick: () => ports.toggleDebug?.(),
  });
  debugBtn.classList.add('w-panel-tool');
  debugBtn.hidden = true;

  const wideBtn = createIconButton({
    icon: glyph('maximize'),
    label: t('world.panel.wide'),
    size: 'sm',
    onClick: () => ports.toggleWide?.(),
  });
  wideBtn.classList.add('w-panel-tool', 'w-panel-wide');
  wideBtn.hidden = true;

  // A narrow column keeps only the glyph; the accessible name stays the whole action.
  const full = createButton({ label: '', size: 'sm', variant: 'secondary', title: t('world.panel.fullHint'),
    onClick: () => ports.conversation(null) });
  full.classList.add('w-panel-full');
  full.innerHTML = iconHtml('messageSquare');
  el('span', 'w-panel-full-label', full).textContent = t('world.panel.full');
  full.setAttribute('aria-label', t('world.panel.fullHint'));
  const close = createIconButton({ icon: glyph('x'), label: t('world.panel.close'), size: 'sm', onClick: () => ports.close() });
  close.classList.add('w-panel-close');
  actions.append(deskBackBtn, brainBtn, debugBtn, wideBtn, full, close);
  const body = el('section', 'w-brief');
  body.hidden = true;
  body.tabIndex = -1;
  body.setAttribute('aria-labelledby', name.id);
  let personId = '';
  let currentViewMode: 'brief' | 'chat' = 'brief';
  let customKind: CustomHeaderSpec['kind'] | null = null;
  // The question card's state for the open person: the page shown, the mounted answer controls (kept so a
  // draft survives live repaints) and the questions answered here (still shown, marked answered, after the
  // office stops listing them). The result's disclosure survives repaints too.
  let questionId = '';
  const answers = new Map<string, GuidanceAnswerMount>();
  const answeredHere = new Map<string, BriefDecision>();
  // Questions settled here on their default (shown confirmed), and confirmations still in flight or failed.
  const confirmedHere = new Set<string>();
  const confirming = new Map<string, 'pending' | 'failed'>();
  let lastRender: { brief: Brief; identity: PanelIdentity; now: number } | null = null;
  let resultOpen = false;
  let tasksOpen = false;
  let boardActionPending = false;
  let paperShowcase: ProjectPaperShowcaseHandle | null = null;
  let paperShowcaseAnchor: Comment | null = null;
  let paperShowcaseGen = 0;
  let paperShowcaseLoadingPath = '';
  function clearPaperShowcase() {
    paperShowcaseGen++;
    paperShowcaseLoadingPath = '';
    paperShowcase?.destroy();
    paperShowcase = null;
    paperShowcaseAnchor?.remove();
    paperShowcaseAnchor = null;
  }
  function resetPerson() {
    resultOpen = false;
    tasksOpen = false;
    boardActionPending = false;
    clearPaperShowcase();
    for (const mount of answers.values()) mount.dispose();
    answers.clear();
    answeredHere.clear();
    confirmedHere.clear();
    confirming.clear();
    questionId = '';
  }
  const markdownHtml = (source: string) => {
    const holder = document.createElement('div');
    renderText(source, holder);
    return holder.innerHTML;
  };

  function heading(parent: HTMLElement, text: string, tone = '', count?: number): HTMLElement {
    const node = el('h3', `w-brief-head${tone ? ` w-tone-${tone}` : ''}`, parent);
    node.textContent = text;
    if (count !== undefined) el('span', 'w-brief-count', node).textContent = String(count);
    return node;
  }
  function section(parent: HTMLElement, name: string): HTMLElement {
    const node = el('section', 'w-brief-section', parent);
    node.dataset.section = name;
    return node;
  }
  function rerender() {
    if (lastRender && personId === lastRender.brief.person.id && !customKind) {
      render(lastRender.brief, lastRender.identity, lastRender.now, currentViewMode);
    }
  }
  function markAnswered(decision: BriefDecision) {
    if (answeredHere.has(decision.guidanceId)) return;
    answeredHere.set(decision.guidanceId, decision);
    ports.answered(decision);
    rerender();
  }
  function confirmDefault(decision: BriefDecision) {
    if (confirming.get(decision.guidanceId) === 'pending') return;
    confirming.set(decision.guidanceId, 'pending');
    rerender();
    const owner = personId;
    void ports.confirmDefault(decision).then(() => {
      if (personId !== owner) return;
      confirming.delete(decision.guidanceId);
      confirmedHere.add(decision.guidanceId);
      // Remount the answer control so it reads the confirmed card from its Turn.
      answers.get(decision.guidanceId)?.dispose();
      answers.delete(decision.guidanceId);
      markAnswered(decision);
    }, () => {
      if (personId !== owner) return;
      confirming.set(decision.guidanceId, 'failed');
      rerender();
    });
  }
  function answerFor(decision: BriefDecision): GuidanceAnswerMount {
    const known = answers.get(decision.guidanceId);
    if (known) return known;
    const bound = ports.answerPorts(decision);
    const observe = (value: ChoiceInteraction) => {
      if (value.state === 'answered') queueMicrotask(() => markAnswered(decision));
      return value;
    };
    const observed: ChoicePorts | undefined = bound && {
      ...bound,
      load: async (id, signal) => observe(await bound.load(id, signal)),
      submit: async (id, response, command, signal) => observe(await bound.submit(id, response, command, signal)),
    };
    const mount = mountGuidanceAnswerFor(document, decision.guidanceId, observed, markdownHtml, { submitOnChoose: true });
    answers.set(decision.guidanceId, mount);
    return mount;
  }
  function questionCard(parent: HTMLElement, decisions: BriefDecision[]) {
    let index = decisions.findIndex(item => item.guidanceId === questionId);
    if (index < 0) index = 0;
    const decision = decisions[index];
    questionId = decision.guidanceId;
    const answered = answeredHere.has(decision.guidanceId);
    const confirmed = confirmedHere.has(decision.guidanceId);
    const card = el('section', 'w-question-card', parent);
    card.dataset.guidanceId = decision.guidanceId;
    card.dataset.state = confirmed ? 'confirmed' : answered ? 'answered' : 'open';
    const top = el('header', 'w-question-top', card);
    heading(top, t('world.brief.decisions'), 'decision');
    if (answered) el('span', 'w-question-badge', top).textContent = t(confirmed ? 'world.brief.confirmed' : 'world.brief.answered');
    if (decisions.length > 1) {
      const pager = el('div', 'w-question-pager', top);
      const step = (delta: number) => {
        questionId = decisions[(index + delta + decisions.length) % decisions.length].guidanceId;
        rerender();
        body.querySelector<HTMLElement>(`.w-question-pager [data-step="${delta}"]`)?.focus({ preventScroll: true });
      };
      const previous = createButton({ label: '‹', size: 'sm', variant: 'ghost', onClick: () => step(-1) });
      previous.dataset.step = '-1';
      previous.setAttribute('aria-label', t('world.brief.question.previous'));
      const count = el('span', 'w-question-count', pager);
      count.textContent = `${index + 1}/${decisions.length}`;
      count.setAttribute('aria-live', 'polite');
      const next = createButton({ label: '›', size: 'sm', variant: 'ghost', onClick: () => step(1) });
      next.dataset.step = '1';
      next.setAttribute('aria-label', t('world.brief.question.next'));
      pager.prepend(previous);
      pager.append(next);
    }
    if (decisions.length > 1 && (ports.openAttentionItem || ports.openDesk)) {
      const bulkBanner = el('div', 'w-question-bulk-banner', card);
      const openAllBtn = createButton({
        label: t('world.brief.viewAllInbox', { count: decisions.length }),
        size: 'sm',
        variant: 'secondary',
        onClick: () => {
          if (ports.openAttentionItem) {
            ports.openAttentionItem({ conversationId: personId, tab: 'action' });
          } else {
            ports.openDesk?.('inbox');
          }
        },
      });
      openAllBtn.classList.add('w-question-inbox-all');
      openAllBtn.dataset.action = 'world-open-all-decisions';
      bulkBanner.append(openAllBtn);
    }
    const meta = el('p', 'w-meta w-question-meta', card);
    meta.textContent = [decision.project ? t('world.brief.project', { name: decision.project }) : '',
      t(decision.blocking ? 'world.brief.blocking' : 'world.brief.nonBlocking')].filter(Boolean).join(' · ');
    card.append(answerFor(decision).node);
    const actions = el('div', 'w-question-actions', card);
    if (!decision.blocking && !answered) {
      const pending = confirming.get(decision.guidanceId) === 'pending';
      const confirm = createButton({ label: t('world.brief.confirmDefault'), size: 'sm', variant: 'primary',
        disabled: pending, onClick: () => confirmDefault(decision) });
      confirm.classList.add('w-question-confirm');
      confirm.title = t('world.brief.confirmDefaultTitle');
      actions.append(confirm);
      if (confirming.get(decision.guidanceId) === 'failed') {
        const error = el('p', 'w-question-error', card);
        error.setAttribute('role', 'alert');
        error.textContent = t('world.brief.confirmFailed');
      }
    }
    const inChat = el('button', 'w-link w-link-primary', actions);
    inChat.type = 'button';
    inChat.textContent = t('world.brief.answer');
    inChat.dataset.turn = decision.turn.turnId;
    inChat.addEventListener('click', () => ports.answerInChat(decision));
  }

  function check(list: HTMLElement, item: BriefCheck) {
    const row = el('li', 'w-check', list);
    row.dataset.verdict = item.verdict;
    const icon = el('span', 'w-check-icon', row);
    icon.textContent = VERDICT_ICON[item.verdict];
    icon.title = t(VERDICT_KEYS[item.verdict]);
    icon.setAttribute('role', 'img');
    icon.setAttribute('aria-label', t(VERDICT_KEYS[item.verdict]));
    const text = el('div', 'w-check-text', row);
    renderText(item.text, el('div', '', text));
    if (item.evidence) renderText(item.evidence, el('div', 'w-check-evidence', text));
  }

  const WAIT_KIND_KEYS = {
    ready_to_dispatch: 'coordinatorProgress.waitKind.ready_to_dispatch',
    owner_decision: 'coordinatorProgress.waitKind.owner_decision',
    owner_action: 'coordinatorProgress.waitKind.owner_action',
    dangling_decision: 'coordinatorProgress.waitKind.dangling_decision',
    external_resource: 'coordinatorProgress.waitKind.external_resource',
    terminal_limit: 'coordinatorProgress.waitKind.terminal_limit',
    orphaned_dispatch: 'coordinatorProgress.waitKind.orphaned_dispatch',
    dependency: 'coordinatorProgress.waitKind.dependency',
  } as const;
  type WorldDisplayWaitKind = keyof typeof WAIT_KIND_KEYS;
  function worldWaitKindKey(kind?: CoordinatorProgressWaitKind): (typeof WAIT_KIND_KEYS)[WorldDisplayWaitKind] | undefined {
    return kind && kind in WAIT_KIND_KEYS ? WAIT_KIND_KEYS[kind as WorldDisplayWaitKind] : undefined;
  }

  function worldReviveRowLabel(waitKind: CoordinatorProgressWaitKind): string {
    if (waitKind === 'owner_action') return t('coordinatorProgress.reviveRow.owner_action');
    if (waitKind === 'dangling_decision') return t('coordinatorProgress.reviveRow.dangling');
    if (waitKind === 'external_resource') return t('coordinatorProgress.reviveRow.external');
    return t('coordinatorProgress.reviveRow.ready');
  }

  async function runWorldRevive(req: CoordinatorProgressReviveRequest, trigger: HTMLButtonElement) {
    if (!ports.reviveBoard || boardActionPending) return;
    boardActionPending = true;
    trigger.disabled = true;
    trigger.setAttribute('aria-busy', 'true');
    try {
      const result = await ports.reviveBoard(req);
      if (result && typeof result.disposition === 'string') {
        if (result.disposition === 'woken') {
          toast(t('coordinatorProgress.revivedToast', { count: result.targetedCount ?? 0 }), { variant: 'success' });
        } else if (result.disposition === 'already_running') {
          toast(t('coordinatorProgress.reviveAlreadyRunning'), { variant: 'info' });
        } else {
          toast(t('coordinatorProgress.reviveNothing'), { variant: 'info' });
        }
      }
    } catch (error) {
      toast(error instanceof Error && error.message ? error.message : t('coordinatorProgress.reviveFailed'), { variant: 'warning' });
    } finally {
      boardActionPending = false;
      trigger.disabled = false;
      trigger.removeAttribute('aria-busy');
    }
  }

  async function runWorldArchiveLimits(projectPath: string, trigger: HTMLButtonElement) {
    if (!ports.archiveLimits || boardActionPending) return;
    boardActionPending = true;
    trigger.disabled = true;
    trigger.setAttribute('aria-busy', 'true');
    try {
      const result = await ports.archiveLimits(projectPath);
      if (result && typeof result.pruned_count === 'number') {
        // pruned_count is the real archived cancelled-row total from the follow-up
        // prune_cancelled receipt (it can include pre-existing cancelled rows).
        toast(
          result.pruned_count > 0
            ? t('coordinatorProgress.prunedToast', { count: result.pruned_count, remaining: result.remaining_count })
            : t('coordinatorProgress.pruneNone'),
          { variant: result.pruned_count > 0 ? 'success' : 'info' },
        );
      }
    } catch (error) {
      toast(error instanceof Error && error.message ? error.message : t('coordinatorProgress.pruneFailed'), { variant: 'warning' });
    } finally {
      boardActionPending = false;
      trigger.disabled = false;
      trigger.removeAttribute('aria-busy');
    }
  }

  function renderBoardTaskRow(list: HTMLElement, task: BriefBoardTask, projectPath: string) {
    const row = el('li', 'w-task', list);
    row.dataset.status = task.status;
    if (task.waitKind) row.dataset.waitKind = task.waitKind;
    el('span', 'w-task-dot', row).setAttribute('aria-hidden', 'true');
    const text = el('div', 'w-task-text', row);
    const headRow = el('div', 'w-task-head', text);
    el('b', '', headRow).textContent = task.title;
    const badgeKey = worldWaitKindKey(task.waitKind);
    if (badgeKey) {
      const badge = el('span', 'w-task-wait-kind', headRow);
      badge.dataset.waitKind = task.waitKind;
      badge.textContent = t(badgeKey);
    }
    const detailText = task.whatToDo
      ? [task.whatToDo, task.context].filter(Boolean).join(' · ')
      : (task.waitDetail || task.progress);
    if (detailText) {
      const note = el('span', 'w-task-detail', text);
      note.textContent = detailText;
      note.title = detailText;
    }
    if (task.checkCondition) {
      const details = el('details', 'w-task-check-details', text);
      details.append(createDisclosureSummary(document, t('attention.label.checkCondition')));
      el('code', '', details).textContent = task.checkCondition;
    }
    if (task.waitKind === 'dangling_decision') {
      const notice = el('span', 'w-task-dangling-note', text);
      notice.textContent = t('coordinatorProgress.danglingNotice');
    }
    if (task.waitKind === 'owner_decision') {
      if (task.linkedDecision) {
        const decision = task.linkedDecision;
        const btn = createButton({
          label: t('coordinatorProgress.answerQuestion'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => ports.answerInChat(decision),
        });
        btn.classList.add('w-task-action');
        btn.dataset.action = 'world-answer-question';
        btn.dataset.guidanceId = decision.guidanceId;
        text.append(btn);
      } else if (ports.openAttentionItem) {
        const openAttn = ports.openAttentionItem;
        const btn = createButton({
          label: t('coordinatorProgress.answerQuestion'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => openAttn({
            ...(task.key ? { taskKey: task.key } : {}),
            ...(task.questionId ? { guidanceId: task.questionId } : {}),
            ...(personId ? { conversationId: personId } : {}),
          }),
        });
        btn.classList.add('w-task-action');
        btn.dataset.action = 'world-open-attention';
        text.append(btn);
      }
    } else if (task.waitKind === 'owner_action') {
      const actionBar = el('div', 'w-task-actions', text);
      if (ports.openAttentionItem) {
        const openAttn = ports.openAttentionItem;
        const handleBtn = createButton({
          label: t('coordinatorProgress.handleAction'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => openAttn({
            ...(task.key ? { taskKey: task.key } : {}),
            ...(personId ? { conversationId: personId } : {}),
          }),
        });
        handleBtn.classList.add('w-task-action');
        handleBtn.dataset.action = 'world-open-attention';
        actionBar.append(handleBtn);
      }
      if (ports.reviveBoard && projectPath) {
        const recheckBtn = createButton({
          label: worldReviveRowLabel('owner_action'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            void runWorldRevive({
              path: projectPath,
              ...(task.key ? { task_keys: [task.key] } : {}),
              mode: 'owner_action',
            }, recheckBtn);
          },
        });
        recheckBtn.classList.add('w-task-action');
        recheckBtn.dataset.action = 'world-revive-task';
        recheckBtn.dataset.waitKind = 'owner_action';
        recheckBtn.disabled = boardActionPending;
        actionBar.append(recheckBtn);
      }
      if (!actionBar.childElementCount) actionBar.remove();
    } else if (task.waitKind && isRevivableWaitKind(task.waitKind) && ports.reviveBoard && projectPath) {
      const kind = task.waitKind;
      const btn = createButton({
        label: worldReviveRowLabel(kind),
        size: 'sm',
        variant: 'ghost',
        onClick: () => {
          void runWorldRevive({
            path: projectPath,
            ...(task.key ? { task_keys: [task.key] } : {}),
            mode: reviveModeForWaitKind(kind),
          }, btn);
        },
      });
      btn.classList.add('w-task-action');
      btn.dataset.action = 'world-revive-task';
      btn.dataset.waitKind = kind;
      btn.disabled = boardActionPending;
      text.append(btn);
    }
  }

  function leadNow(parent: HTMLElement, brief: Brief, now: number) {
    const board = brief.board;
    if (!board) return;
    const block = section(parent, 'now');
    const top = heading(block, t('world.brief.now'));
    if (board.updatedAt) el('span', 'w-brief-when', top).textContent = t('world.brief.updated', { when: ago(board.updatedAt, now) });
    const card = el('div', 'w-card w-now', block);
    if (board.summary) el('p', 'w-now-summary', card).textContent = board.summary;
    const meter = el('div', 'w-meter', card);
    const bar = el('div', 'w-progress', meter);
    bar.style.setProperty('--done', String(board.total ? board.done / board.total : 0));
    bar.setAttribute('role', 'img');
    const label = t('world.team.board', { done: board.done, total: board.total });
    bar.setAttribute('aria-label', label);
    el('span', 'w-meta', meter).textContent = label;
    const activeCount = board.tasks.filter(task => task.status === 'in_progress').length;
    const pendingCount = board.tasks.length - activeCount;
    if (activeCount > 0 || pendingCount > 0 || board.done > 0 || board.limits.length > 0) {
      const chips = el('div', 'w-now-chips', card);
      if (activeCount > 0) {
        const chip = el('span', 'w-now-chip', chips);
        chip.dataset.tone = 'active';
        chip.textContent = t('coordinatorProgress.sidebar.active', { count: activeCount });
      }
      if (pendingCount > 0) {
        const chip = el('span', 'w-now-chip', chips);
        chip.dataset.tone = 'pending';
        chip.textContent = t('coordinatorProgress.sidebar.pending', { count: pendingCount });
      }
      if (board.danglingCount > 0) {
        const chip = el('span', 'w-now-chip', chips);
        chip.dataset.tone = 'dangling';
        chip.textContent = `${t('coordinatorProgress.waitKind.dangling_decision')} ${board.danglingCount}`;
      }
      if (board.externalWaitCount > 0) {
        const chip = el('span', 'w-now-chip', chips);
        chip.dataset.tone = 'external';
        chip.textContent = `${t('coordinatorProgress.waitKind.external_resource')} ${board.externalWaitCount}`;
      }
      if (board.done > 0) {
        const chip = el('span', 'w-now-chip', chips);
        chip.dataset.tone = 'done';
        chip.textContent = t('coordinatorProgress.pruneCount.completed', { count: board.done });
      }
      if (board.revivableCount > 0 && ports.reviveBoard && board.projectPath) {
        const reviveAll = createButton({
          label: t('coordinatorProgress.reviveAction'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            void runWorldRevive({ path: board.projectPath, mode: 'all' }, reviveAll);
          },
        });
        reviveAll.classList.add('w-now-revive');
        reviveAll.dataset.action = 'world-revive-board';
        reviveAll.disabled = boardActionPending;
        chips.append(reviveAll);
      }
    }
    if (board.tasks.length) {
      // The open tasks fold under the summary, so the timeline stays in view however long the board is.
      const fold = el('details', 'w-tasks-fold', card);
      const summary = createDisclosureSummary(document, t('world.brief.openTasks', { count: board.tasks.length }));
      summary.classList.add('w-tasks-summary');
      fold.append(summary);
      fold.open = tasksOpen;
      fold.addEventListener('toggle', () => { tasksOpen = fold.open; });
      const list = el('ul', 'w-tasks', fold);
      for (const task of board.tasks) renderBoardTaskRow(list, task, board.projectPath);
    }
    if (board.limits.length) {
      const limitsBox = el('section', 'w-limits', card);
      limitsBox.dataset.section = 'limits';
      const limitsHead = el('div', 'w-limits-head', limitsBox);
      el('span', 'w-limits-title', limitsHead).textContent = t('coordinatorProgress.limitsHeading', { count: board.limits.length });
      if (ports.archiveLimits && board.projectPath) {
        const archiveBtn = createButton({
          label: t('coordinatorProgress.archiveLimitsAction'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => { void runWorldArchiveLimits(board.projectPath, archiveBtn); },
        });
        archiveBtn.dataset.action = 'world-archive-limits';
        archiveBtn.disabled = boardActionPending;
        limitsHead.append(archiveBtn);
      }
      const limitsList = el('ul', 'w-tasks w-limits-list', limitsBox);
      for (const item of board.limits) renderBoardTaskRow(limitsList, item, board.projectPath);
    }
  }

  function workerNow(parent: HTMLElement, brief: Brief) {
    if (brief.steps.length) {
      const block = section(parent, 'now');
      heading(block, t('world.brief.now'));
      const card = el('div', 'w-card w-now', block);
      const steps = el('ol', 'w-steps', card);
      steps.setAttribute('aria-label', t('world.brief.stepsLabel'));
      for (const item of brief.steps) {
        const step = el('li', 'w-step', steps);
        step.dataset.done = String(item.done);
        if (item.failed) step.dataset.failed = 'true';
        step.textContent = t(STEP_KEYS[item.step]);
        if (item.step === 'reviewed' && brief.review) step.title = t(REVIEW_KEYS[brief.review.decision]);
      }
      const facts: string[] = [];
      if (brief.review) facts.push(t(REVIEW_KEYS[brief.review.decision]));
      const met = brief.checks.filter(item => item.verdict === 'met').length;
      if (brief.checks.length && brief.review) facts.push(t('world.brief.checksMet', { met, total: brief.checks.length }));
      if (facts.length || brief.delivery) {
        const meta = el('p', 'w-meta w-now-facts', card);
        meta.textContent = facts.join(' · ');
        if (brief.delivery) {
          meta.dataset.delivery = brief.delivery.status;
          if (facts.length) meta.append(' · ');
          meta.append(brief.delivery.status === 'blocked'
            ? t('world.brief.deliveryBlocked', { reason: brief.delivery.reason || localizedDeliveryState(brief.delivery.status) })
            : t('world.brief.deliveryState', { state: localizedDeliveryState(brief.delivery.status) }), ' ');
          const sha = el('code', '', meta);
          sha.textContent = brief.delivery.checkpoint.slice(0, 10);
          sha.title = brief.delivery.checkpoint;
        }
      }
    }
    if (brief.task) {
      const block = section(parent, 'task');
      heading(block, t('world.brief.task'));
      renderText(brief.task, el('div', 'w-markdown w-task-brief', block));
    }
    const lead = brief.lead;
    if (lead.kind === 'result') {
      const block = section(parent, 'result');
      heading(block, t(lead.status === 'failed' ? 'world.brief.stopped' : 'world.brief.result'), lead.status === 'failed' ? 'exception' : '');
      const paragraphs = lead.markdown.trim().split(/\n\s*\n/);
      const holder = el('div', 'w-markdown w-result', block);
      holder.id = `w-result-${brief.person.id}`;
      renderText(resultOpen ? lead.markdown : paragraphs[0], holder);
      if (paragraphs.length > 1) {
        const toggle = el('button', 'w-link', block);
        toggle.type = 'button';
        toggle.textContent = t(resultOpen ? 'world.brief.showLess' : 'world.brief.showAll');
        toggle.setAttribute('aria-expanded', String(resultOpen));
        toggle.setAttribute('aria-controls', holder.id);
        toggle.addEventListener('click', () => {
          resultOpen = !resultOpen;
          rerender();
          body.querySelector<HTMLElement>('[data-section="result"] .w-link')?.focus({ preventScroll: true });
        });
      }
    }
    if (brief.checks.length) {
      const block = section(parent, 'checks');
      heading(block, t('world.brief.checks'));
      const list = el('ul', 'w-checks', block);
      for (const item of brief.checks) check(list, item);
    }
  }

  function fileChip(parent: HTMLElement, file: BriefFile) {
    const chip = el('button', 'w-file-chip', parent);
    chip.type = 'button';
    chip.dataset.visual = file.visual;
    chip.innerHTML = iconHtml(GLYPHS[file.visual]);
    el('span', '', chip).textContent = file.name;
    chip.title = file.path || file.name;
    chip.setAttribute('aria-label', t('world.brief.openFile', { name: file.name }));
    chip.addEventListener('click', () => ports.open(file.item));
  }

  function entry(list: HTMLElement, item: BriefEntry) {
    const tone = TONE[item.visual];
    const row = el('li', 'w-entry', list);
    row.dataset.visual = item.visual;
    row.dataset.tone = tone;
    el('span', 'w-entry-dot', row).setAttribute('aria-hidden', 'true');
    const open = el('button', 'w-entry-open', row);
    open.type = 'button';
    const meta = el('span', 'w-entry-meta', open);
    const time = el('time', 'w-entry-time', meta);
    time.dateTime = safeIsoString(item.at);
    time.textContent = clock(item.at);
    const kind = el('span', 'w-kind', meta);
    kind.dataset.tone = tone;
    kind.textContent = kindLabel(item.item);
    el('span', 'w-entry-title', open).textContent = item.title;
    const summary = gist(item.summary);
    if (summary && summary !== item.title) el('span', 'w-entry-summary', open).textContent = summary;
    open.addEventListener('click', () => ports.open(item.item));
    if (item.files.length) {
      const files = el('div', 'w-entry-files', row);
      files.setAttribute('role', 'group');
      files.setAttribute('aria-label', t('world.brief.files'));
      for (const file of item.files) fileChip(files, file);
    }
  }

  /** While the journal loads, a lead's latest report (already read by the office) stands in for its timeline. */
  function provisional(brief: Brief): BriefEntry | null {
    const lead = brief.lead;
    if (lead.kind !== 'report') return null;
    const item: LeadDeliverable = { id: `report:${lead.turn.turnId}`, kind: 'report', reportKind: lead.reportKind, title: lead.title,
      projectPath: '', createdAt: lead.at, summary: lead.markdown.startsWith(lead.title) ? lead.markdown.slice(lead.title.length) : lead.markdown,
      source: { conversationId: brief.person.id, turnId: lead.turn.turnId, ...(lead.turn.ordinal !== undefined ? { ordinal: lead.turn.ordinal } : {}) } };
    return { item, visual: lead.reportKind, at: lead.at, title: lead.title, summary: item.summary || '', task: '', files: [] };
  }

  function skeleton(parent: HTMLElement) {
    const rows = el('div', 'w-skeleton', parent);
    rows.setAttribute('aria-hidden', 'true');
    for (const width of ['72%', '54%', '64%']) el('i', '', rows).style.setProperty('--w', width);
  }

  function timeline(parent: HTMLElement, brief: Brief, now: number) {
    const journal = brief.journal;
    const block = section(parent, 'progress');
    const count = journal.days.reduce((sum, day) => sum + day.entries.length, 0);
    heading(block, t('world.brief.progress'), '', journal.status === 'ok' ? count : undefined);
    block.setAttribute('aria-busy', String(journal.status === 'loading'));
    const stand = journal.status === 'loading' || journal.status === 'unavailable' ? provisional(brief) : null;
    if (stand) {
      el('h4', 'w-day', block).textContent = deliverableDayLabel(safeDayStart(stand.at), now, locale());
      entry(el('ol', 'w-timeline', block), stand);
    }
    if (journal.status === 'loading') {
      el('p', 'w-visually-hidden', block).textContent = t('world.brief.loading');
      skeleton(block);
      const cancel = createButton({ label: t('common.cancel'), size: 'sm', variant: 'secondary', onClick: () => ports.cancel() });
      cancel.classList.add('w-journal-action');
      block.append(cancel);
      return;
    }
    if (stand) return;
    if (journal.status === 'error') {
      const note = el('p', 'w-empty-note', block);
      note.textContent = t('world.brief.failed');
      if (journal.error) {
        const reason = el('span', 'w-error-reason', note);
        reason.textContent = ` ${journal.error}`;
        reason.title = journal.error;
      }
      const retry = createButton({ label: t('world.brief.retry'), size: 'sm', variant: 'secondary', onClick: () => ports.retry() });
      retry.classList.add('w-journal-action');
      note.append(' ', retry);
      return;
    }
    if (!count) {
      el('p', 'w-empty-note', block).textContent = t('world.brief.noTimeline');
      return;
    }
    for (const day of journal.days) {
      el('h4', 'w-day', block).textContent = deliverableDayLabel(day.start, now, locale());
      const list = el('ol', 'w-timeline', block);
      for (const item of day.entries) entry(list, item);
    }
    if (journal.more) {
      const more = createButton({ label: t('world.brief.more'), size: 'sm', variant: 'secondary', disabled: journal.loadingMore,
        onClick: () => ports.more() });
      more.classList.add('w-more');
      block.append(more);
    }
  }

  function files(parent: HTMLElement, brief: Brief, now: number) {
    const journal = brief.journal;
    if (journal.status !== 'ok') return;
    const block = section(parent, 'files');
    heading(block, t('world.brief.files'), '', journal.files.length);
    if (!journal.files.length) {
      el('p', 'w-empty-note', block).textContent = t('world.brief.noFiles');
      return;
    }
    const list = el('ul', 'w-files', block);
    for (const file of journal.files) {
      const row = el('li', 'w-card w-file', list);
      row.dataset.visual = file.visual;
      const open = el('button', 'w-file-open', row);
      open.type = 'button';
      open.title = file.path || file.name;
      open.setAttribute('aria-label', t('world.brief.openFile', { name: file.name }));
      const icon = el('span', 'w-file-icon', open);
      icon.innerHTML = iconHtml(GLYPHS[file.visual]);
      const text = el('span', 'w-file-text', open);
      el('b', '', text).textContent = file.name;
      el('span', '', text).textContent = [deliverableDayLabel(safeDayStart(file.at), now, locale()), clock(file.at), size(file.sizeBytes)]
        .filter(Boolean).join(' · ');
      open.addEventListener('click', () => ports.open(file.item));
      if (file.item.artifactId) {
        const download = el('a', 'ui-icon-btn ui-icon-btn--sm w-file-download', row);
        download.href = ports.downloadUrl(file.item.artifactId);
        download.setAttribute('download', file.name);
        download.innerHTML = iconHtml('download');
        download.title = t('world.brief.download', { name: file.name });
        download.setAttribute('aria-label', t('world.brief.download', { name: file.name }));
      }
    }
  }

  function payrollAndHarness(parent: HTMLElement, brief: Brief, identity: PanelIdentity) {
    const wage = identity.wageCny ?? 0;
    const saved = identity.cacheSavingsCny ?? 0;
    const harness = identity.harness;
    const activeSwarms = harness ? harness.swarmsRunning + harness.swarmsQueued : 0;
    const activeCommands = harness ? harness.commandsRunning : 0;
    const hasHarness = activeSwarms > 0 || activeCommands > 0;
    if (wage <= 0 && !hasHarness && brief.person.role === 'worker') return;

    const block = section(parent, 'payroll');
    heading(block, t('world.brief.payroll'));
    const card = el('div', 'w-card w-slip-card', block);

    const row = el('div', 'w-slip-row', card);
    const amountWrap = el('div', 'w-slip-main', row);
    el('strong', 'w-slip-wage', amountWrap).textContent = formatWageCny(wage);
    if (saved >= 0.01) {
      el('span', 'w-slip-saved', amountWrap).textContent = t('world.payroll.savedPill', { saved: formatWageCny(saved, true) });
    }
    if (identity.primaryModel) {
      const tail = identity.primaryModel.split('/').pop() || identity.primaryModel;
      el('code', 'w-slip-model', row).textContent = tail;
    }

    const slipActions = el('div', 'w-slip-actions', card);
    if (hasHarness) {
      const pill = el('span', 'w-slip-harness', slipActions);
      pill.textContent = t('world.person.harness', {
        swarms: activeSwarms,
        commands: activeCommands,
      });
    }
    if (ports.openPayroll) {
      const ledgerBtn = el('button', 'w-link', slipActions);
      ledgerBtn.type = 'button';
      ledgerBtn.textContent = t('world.brief.viewLedger');
      ledgerBtn.addEventListener('click', () => ports.openPayroll?.());
    }
    if (ports.setViewMode) {
      const liveBtn = el('button', 'w-link w-link-primary', slipActions);
      liveBtn.type = 'button';
      liveBtn.textContent = t('world.panel.openChat');
      liveBtn.addEventListener('click', () => ports.setViewMode?.('chat'));
    }
  }

  function render(brief: Brief, identity: PanelIdentity, now: number, viewMode: 'brief' | 'chat' = 'brief') {
    const person = brief.person;
    if (person.id !== personId) resetPerson();
    lastRender = { brief, identity, now };
    personId = person.id;
    currentViewMode = viewMode;
    customKind = null;
    head.dataset.person = person.id;
    head.dataset.mode = viewMode;
    head.hidden = false;
    body.hidden = viewMode === 'chat';
    portrait.hidden = false;
    customIcon.hidden = true;
    head.style.setProperty('--c', identity.color);
    body.style.setProperty('--c', identity.color);
    portrait.style.cssText = portraitStyle(person, worldTheme(), 92);
    name.textContent = person.name;
    name.title = person.detail ? `${person.name} — ${person.detail}` : person.name;
    status.hidden = false;
    status.textContent = identity.state;
    status.dataset.tone = identity.tone;
    team.textContent = identity.team;
    team.hidden = !identity.team;

    const badgeNodes: HTMLElement[] = [];
    if ((identity.failedWorkers ?? 0) > 0) {
      const b = document.createElement('span');
      b.className = 'w-panel-badge';
      b.dataset.tone = 'exception';
      b.textContent = t('world.panel.failedBadge', { count: identity.failedWorkers! });
      badgeNodes.push(b);
    }
    if ((identity.queueDepth ?? 0) > 0) {
      const b = document.createElement('span');
      b.className = 'w-panel-badge';
      b.dataset.tone = 'decision';
      b.textContent = t('world.panel.queueBadge', { count: identity.queueDepth! });
      badgeNodes.push(b);
    }
    if (identity.dirtyCheckout) {
      const b = document.createElement('span');
      b.className = 'w-panel-badge';
      b.dataset.tone = 'exception';
      b.textContent = t('world.panel.dirtyBadge');
      badgeNodes.push(b);
    }
    opsBadges.replaceChildren(...badgeNodes);
    opsBadges.hidden = badgeNodes.length === 0;

    const wage = identity.wageCny ?? 0;
    wagePill.hidden = wage <= 0;
    if (wage > 0) wagePill.textContent = formatWageCny(wage, true);

    modeSwitch.hidden = !ports.setViewMode;
    briefTabBtn.setAttribute('aria-selected', String(viewMode === 'brief'));
    briefTabBtn.dataset.active = String(viewMode === 'brief');
    chatTabBtn.setAttribute('aria-selected', String(viewMode === 'chat'));
    chatTabBtn.dataset.active = String(viewMode === 'chat');

    deskBackBtn.hidden = true;
    brainBtn.hidden = !(viewMode === 'chat' && identity.isProject && ports.openProjectBrain);
    debugBtn.hidden = !(viewMode === 'chat' && ports.toggleDebug);
    wideBtn.hidden = !(viewMode === 'chat' && ports.toggleWide);
    full.hidden = false;

    if (viewMode === 'chat') return;

    const restoreJournalFocus = body.contains(document.activeElement)
      && document.activeElement?.classList.contains('w-journal-action');
    body.replaceChildren();
    const listed = new Set(brief.decisions.map(item => item.guidanceId));
    const decisions = [...brief.decisions, ...[...answeredHere.values()].filter(item => !listed.has(item.guidanceId))]
      .sort((a, b) => Number(b.blocking) - Number(a.blocking) || a.at - b.at);
    for (const [id, mount] of answers) {
      if (decisions.some(item => item.guidanceId === id)) continue;
      mount.dispose();
      answers.delete(id);
    }
    if (decisions.length) questionCard(body, decisions);
    if (brief.overdue.length) {
      const block = section(body, 'overdue');
      heading(block, t('world.brief.overdue'), 'exception');
      const list = el('ul', 'w-list', block);
      for (const item of brief.overdue) {
        el('li', '', list).textContent = `${item.title} · ${t('world.brief.dueAgo', { when: ago(item.dueAt, now) })}`;
      }
    }
    const projectPath = identity.isProject
      ? (brief.board?.projectPath || (brief.person.team && brief.person.team !== 'router' && brief.person.team !== 'watchdog' ? brief.person.team : ''))
      : '';
    if (projectPath) {
      if (paperShowcase) {
        paperShowcase.setProjectPath(projectPath);
        body.append(paperShowcase.el);
      } else if (createPaperShowcase) {
        paperShowcase = createPaperShowcase({ projectPath, variant: 'world' });
        body.append(paperShowcase.el);
      } else {
        const anchor = document.createComment('paper-showcase');
        paperShowcaseAnchor = anchor;
        body.append(anchor);
        if (paperShowcaseLoadingPath !== projectPath) {
          const ticket = ++paperShowcaseGen;
          const owner = personId;
          paperShowcaseLoadingPath = projectPath;
          void import('../paper/project-paper-showcase').then(({ createProjectPaperShowcase }) => {
            createPaperShowcase = createProjectPaperShowcase;
            if (ticket === paperShowcaseGen) paperShowcaseLoadingPath = '';
            if (ticket !== paperShowcaseGen || personId !== owner || customKind !== null || currentViewMode !== 'brief') return;
            if (!paperShowcaseAnchor || paperShowcaseAnchor.parentNode !== body) return;
            const handle = createProjectPaperShowcase({ projectPath, variant: 'world' });
            paperShowcase = handle;
            paperShowcaseAnchor.replaceWith(handle.el);
            paperShowcaseAnchor = null;
          }).catch(error => {
            if (ticket === paperShowcaseGen) {
              paperShowcaseLoadingPath = '';
              paperShowcaseAnchor?.remove();
              paperShowcaseAnchor = null;
            }
            console.warn('[WorldPanel] paper showcase unavailable', error);
          });
        }
      }
    } else {
      clearPaperShowcase();
    }
    payrollAndHarness(body, brief, identity);
    if (person.role === 'worker') workerNow(body, brief);
    else leadNow(body, brief, now);
    if (person.role !== 'worker' || brief.journal.days.length) timeline(body, brief, now);
    files(body, brief, now);
    const footer = el('footer', 'w-classic-note', body);
    el('p', '', footer).textContent = t('world.brief.classicNote');
    const footerActions = el('div', 'w-classic-note-actions', footer);
    if (ports.setViewMode) {
      const dockChatBtn = createButton({
        label: t('world.panel.openChat'),
        size: 'sm',
        variant: 'primary',
        onClick: () => ports.setViewMode?.('chat'),
      });
      dockChatBtn.classList.add('w-open-dock-chat');
      footerActions.append(dockChatBtn);
    }
    const classic = createButton({ label: t('world.brief.openClassic'), size: 'sm', variant: 'secondary', onClick: () => ports.conversation(null) });
    footerActions.append(classic);
    if (restoreJournalFocus) body.querySelector<HTMLElement>('.w-journal-action')?.focus({ preventScroll: true });
  }

  function renderCustomHeader(spec: CustomHeaderSpec) {
    personId = '';
    customKind = spec.kind;
    lastRender = null;
    clearPaperShowcase();
    head.dataset.person = spec.id;
    head.dataset.mode = spec.kind;
    head.hidden = false;
    body.hidden = true;
    portrait.hidden = true;
    customIcon.hidden = false;
    customIcon.innerHTML = iconHtml(spec.icon);
    head.style.setProperty('--c', spec.color || '#d9b25f');
    name.textContent = spec.title;
    name.title = spec.title;
    status.hidden = true;
    team.textContent = spec.subtitle;
    team.hidden = !spec.subtitle;
    opsBadges.replaceChildren();
    opsBadges.hidden = true;
    const wage = spec.wageCny ?? 0;
    wagePill.hidden = wage <= 0;
    if (wage > 0) wagePill.textContent = formatWageCny(wage, true);
    modeSwitch.hidden = true;
    deskBackBtn.hidden = !(spec.kind === 'chat' && ports.openDesk);
    brainBtn.hidden = !(spec.kind === 'chat' && spec.showProjectBrain && ports.openProjectBrain);
    debugBtn.hidden = !(spec.kind === 'chat' && ports.toggleDebug);
    wideBtn.hidden = !ports.toggleWide;
    full.hidden = spec.kind !== 'chat';
  }

  return {
    head, body,
    render,
    renderCustomHeader,
    setWide(wide: boolean) {
      wideBtn.setAttribute('aria-pressed', String(wide));
      wideBtn.dataset.active = String(wide);
    },
    expandTasks() { tasksOpen = true; },
    person: () => personId,
    isOpen: () => !head.hidden,
    hide() {
      head.hidden = true;
      body.hidden = true;
      personId = '';
      customKind = null;
      resetPerson();
      lastRender = null;
    },
    focus() { body.focus({ preventScroll: true }); },
  };
}
export type Panel = ReturnType<typeof createPanel>;
