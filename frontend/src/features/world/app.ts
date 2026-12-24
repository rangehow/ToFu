/** Tofu office: the game-led primary workspace inside the application shell. Composes the live read-only
 * sources (teams, office facts, daily payroll, background swarms/commands, conversation catalog), the
 * office projection and its report events, the open-plan canvas scene with interactive facilities, the
 * HUD with live payroll ticker and quick launchers, the right-side dock (Brief, live docked Session chat,
 * Company Payroll Ledger, Owner's Command Desk), and per-person deliverables journals, coalesced to one
 * requestAnimationFrame per state change.
 * Entry point: mountWorld (returns teardown, route hook, and docked-chat launcher). */
import { ensureI18nDomains, isI18nDomainLoaded, t } from '../../i18n';
import { iconHtml } from '../../icons';
import { createButton } from '../../ui';
import type { ChoicePorts } from '../../rich-response/choices';
import type {
  CoordinatorProgressReviveRequest,
  CoordinatorProgressReviveResponse,
} from '../../api/project-coordination.generated';
import type { CoordinatorProgressPruneResponse } from '../../api/endpoint-registry/project';
import type { AttentionItem } from '../../api/endpoint-registry/attention';
import type { AttentionStore } from '../../core/attention-store';
import type { AttentionFocusTarget } from '../../surfaces/attention-center';
import type { TurnRef } from './brief';
import type { DeskTab, OfficeDrawer, SessionsFilter } from './drawers';
import { reportEvents } from './events';
import { createHud, type HudChipKind, type PushState } from './hud';
import { createWorldLive, type LiveTeam, type PushPort, type WorldLive } from './live';
import { createJournals } from './journal';
import { alarmCount, busyConversations, factQuestions, type FactsView } from './facts';
import {
  busyOf, memberPerson, newestAssignments, projectOffice, type DeskDocument, type Office, type Person, type PersonLabels, type TeamInput,
} from './model';
import { indexPayroll, localIsoDate, payrollIncreases, type PayrollIndex } from './payroll';
import { assignmentStatus } from '../project-coordination-graph';
import { createOffice } from './office';
import { mapFloorCount } from './layout';
import type { CustomHeaderSpec, Panel, PanelIdentity } from './panel';
import type { OfficeFacility, OfficeViewMode, OpenTarget } from './scene';
import { createDeliverableOpener, runtimeOpenPorts, type DeliverableOpener } from '../lead-deliverables/open';
import { mergeDeliverable, reportDeliverable, type LeadDeliverable } from '../lead-deliverables/model';
import { mountWorldEmptySurface } from '../../surfaces/world-empty';
import { selectWorldHudDeadlineBadge } from '../../surfaces/submission-hub/model';
import type { SubmissionHubData } from '../paper/submission-hub-client';

let createDrawer: typeof import('./drawers').createOfficeDrawer | undefined;
interface PanelBundle {
  createPanel: typeof import('./panel').createPanel;
  projectBrief: typeof import('./brief').projectBrief;
}
let panelBundle: PanelBundle | undefined;
let panelBundlePromise: Promise<PanelBundle> | null = null;
function loadPanelBundle(): Promise<PanelBundle> {
  if (panelBundle) return Promise.resolve(panelBundle);
  if (!panelBundlePromise) {
    panelBundlePromise = Promise.all([import('./panel'), import('./brief')])
      .then(([{ createPanel }, { projectBrief }]) => {
        panelBundle = { createPanel, projectBrief };
        panelBundlePromise = null;
        return panelBundle;
      })
      .catch(error => {
        panelBundlePromise = null;
        throw error;
      });
  }
  return panelBundlePromise;
}

export type ConversationDock = 'closed' | 'brief' | 'chat' | 'payroll' | 'desk';
/** What the world asks of the application shell; it never reaches into chat chrome itself. */
export interface WorldShell {
  /** Leave the office for this person's whole conversation in the classic view, optionally at one Turn. */
  openConversation(conversationId: string, turn: TurnRef | null): void;
  /** Leave the office for this person's conversation at one ask_human question, highlighted, with the
   * composer replying to it. */
  openQuestion(conversationId: string, question: { turnId: string; ordinal?: number; guidanceId: string }): void;
  /** Suspend or resume the shared ConversationTurnStore transport while staying in #/world. */
  setChatSuspended?(suspended: boolean): void;
  /** Open a conversation inside the docked office chat column without leaving #/world. */
  openDockedConversation?(conversationId: string, turn: TurnRef | null): void;
  /** Open an ask_human question inside the docked office chat column without leaving #/world. */
  openDockedQuestion?(conversationId: string, question: { turnId: string; ordinal?: number; guidanceId: string }): void;
  /** Start a fresh conversation inside the docked office chat column. */
  startNewChat?(): void;
  /** Widen or restore the right dock column (`data-dock-wide`). */
  setDockWide?(wide: boolean): void;
  /** The download address of a published file (artifact). */
  downloadUrl(artifactId: string): string;
  /** Ports of the shared answer control for one question's Turn (undefined: not answerable here). */
  answerPorts(conversationId: string, turnId: string): ChoicePorts | undefined;
  /** Settles a non-blocking owner question on its stated default; nothing is sent to the lead. */
  confirmDefault(conversationId: string, guidanceId: string): Promise<void>;
  /** Explicit owner-clicked 1-click revival / readiness-probe wake for a project's idle Coordinator. */
  reviveBoard?(request: CoordinatorProgressReviveRequest): Promise<CoordinatorProgressReviveResponse>;
  /** Explicit owner-clicked 1-click archive of terminal external-boundary (`unavailable: true`) board rows. */
  archiveLimits?(projectPath: string): Promise<CoordinatorProgressPruneResponse>;
  dock(mode: ConversationDock): void;
  classic(): void;
  /** Optional first-run Studio Launchpad & in-office shell launchers. */
  activateOffice?(): Promise<void> | void;
  openPaper?(): void;
  openResources?(): void;
  openSettings?(): void;
  openCommandPalette?(): void;
  openMyDay?(): void;
  openProjectBrain?(projectPath?: string): void;
  toggleDebug?(): void;
  createProject?(): void;
  openSubscriptions?(): void;
  openEdition?(): void;
  readEditionTier?(): Promise<'self_hosted' | 'community' | 'pro' | 'lab' | 'enterprise' | null>;
  attentionStore?: AttentionStore;
  push: PushPort | null;
}
export interface WorldOptions {
  live?: (onChange: () => void) => WorldLive; now?: () => number;
  /** The deliverable opener; default: the application's (lead-deliverables/open.ts) with this office's chat. */
  deliverables?: (openTurn: (conversationId: string, turn: TurnRef) => void) => DeliverableOpener;
}

/** One team's projection input. Office facts, where the server has them, are the authority for who is
 * busy and which owner questions are open (the text still comes from the lead's tail). */
const sourcesOf = (team: LiveTeam) => [team.team, team.assignments, team.progress, team.reports, team.questions];

/** A question answered from its card leaves the office at once (its '?' marker clears); the key is dropped
 * once the reads no longer list it, so the authority decides from then on. */
const answerKey = (conversationId: string, guidanceId: string) => `${conversationId}\u0000${guidanceId}`;

function input(team: LiveTeam, facts: FactsView | null, busy: ReadonlySet<string> | null,
  answered: Set<string>, listed: Set<string>): TeamInput {
  const sources = sourcesOf(team);
  const questions = factQuestions(facts, team.leadId, team.questions.value) ?? team.questions.value;
  for (const question of questions || []) listed.add(answerKey(question.conversationId, question.guidanceId));
  return {
    key: team.key, kind: team.kind, name: team.name, color: team.color, leadId: team.leadId,
    team: team.team.value, assignments: team.assignments.value, progress: team.progress.value,
    reports: team.reports.value,
    reportsDenied: team.reports.denied === true,
    questions: questions && questions.filter(question => !answered.has(answerKey(question.conversationId, question.guidanceId))),
    failed: sources.some(source => source.status === 'error'), held: new Set(),
    ...(busy ? { busy } : {}),
    ...(typeof team.queueDepth === 'number' ? { queueDepth: team.queueDepth } : {}),
    ...(typeof team.failedWorkers === 'number' ? { failedWorkers: team.failedWorkers } : {}),
    ...(team.dirtyCheckout ? { dirtyCheckout: true } : {}),
    ...(team.leadPhase ? { leadPhase: team.leadPhase } : {}),
  };
}

export function mountWorld(root: HTMLElement, shell: WorldShell, options: WorldOptions = {}) {
  const now = options.now || (() => Date.now());
  const stage = document.createElement('div');
  stage.className = 'w-stage';
  let frame = 0;
  let disposed = false;
  let office: Office | null = null;
  let inputs = new Map<string, TeamInput>();
  const held = new Map<string, Map<string, { at: number; reads: number }>>();
  const arrived: DeskDocument[] = [];
  const opened = new Set<string>();
  const answered = new Set<string>();
  const live = (options.live || (onChange => createWorldLive(onChange, shell.push)))(schedule);
  const labels: PersonLabels = {
    router: t('world.role.router'), watchdog: t('world.role.watchdog'), lead: team => t('world.role.lead', { team }),
  };

  let dockMode: ConversationDock = 'closed';
  let dockWide = false;
  let activeConvId = '';
  let activeConvTitle = '';
  let activeConvProjectPath = '';
  let deskTab: DeskTab = 'sessions';
  let deskFilter: SessionsFilter = 'all';
  let incidentRoomKey = '';
  let pendingDeskSearch: string | null = null;
  let pendingInboxFocus: AttentionFocusTarget | null = null;
  let lastPayrollIndex: PayrollIndex | null = null;
  const chipCycle = new Map<HudChipKind, number>();
  const canDockChat = typeof shell.openDockedConversation === 'function';
  const attentionUnsub = shell.attentionStore
    ? shell.attentionStore.subscribe(() => schedule())
    : null;
  shell.attentionStore?.connect();

  let marqueeIds: string[] = [];
  let marqueeActive = false;
  let resetViewBtn: HTMLButtonElement | null = null;
  let marqueeBtn: HTMLButtonElement | null = null;
  const setMarqueeActive = (next: boolean) => {
    marqueeActive = next;
    scene.setMarqueeMode?.(next);
    if (marqueeBtn) marqueeBtn.setAttribute('aria-pressed', String(next));
  };
  const scene = createOffice({
    open: target => open(target),
    onViewChange: zoom => {
      if (!resetViewBtn) return;
      const pct = Math.round(zoom * 100);
      resetViewBtn.textContent = pct <= 101 ? '1:1' : `${pct}%`;
    },
    onMarqueeChange: (ids, commit) => {
      marqueeIds = ids;
      if (commit && marqueeActive) setMarqueeActive(false);
      renderMarqueeBar();
    },
    shortcut: key => handleStageShortcut(key),
  });
  const hud = createHud({
    classic: () => shell.classic(),
    openEdition: shell.openEdition,
    openPayroll: () => openPayrollDrawer(),
    openSubmissions: () => openDeskDrawer('submissions'),
    openDesk: tab => openDeskDrawer(tab || 'sessions', 'all'),
    newChat: shell.startNewChat ? () => startNewChatInOffice() : undefined,
    focusChip: kind => handleChipClick(kind),
    openCommandPalette: shell.openCommandPalette,
    openPaper: shell.openPaper,
    openMyDay: shell.openMyDay,
    openResources: shell.openResources,
    openSettings: shell.openSettings,
  });
  let submissionHubData: SubmissionHubData | null = null;
  let submissionHubUnsub: (() => void) | null = null;
  let refreshSubmissionHub: ((force?: boolean) => void) | null = null;
  void import('../paper/submission-hub-client').then((mod) => {
    if (disposed) return;
    refreshSubmissionHub = (force = false) => { void mod.loadSubmissionHub(force); };
    submissionHubData = mod.getSubmissionHubState().data;
    submissionHubUnsub = mod.subscribeSubmissionHub((st) => {
      if (disposed) return;
      submissionHubData = st.data;
      if (st.data && (st.data.campaigns.length > 0 || st.data.all_papers.length > 0) && !isI18nDomainLoaded('paper')) {
        void ensureI18nDomains('paper').then(() => { if (!disposed) schedule(); }).catch(() => {});
      }
      schedule();
    });
    if (mod.getSubmissionHubState().status === 'idle') {
      void mod.loadSubmissionHub(false);
    } else if (submissionHubData) {
      schedule();
    }
  }).catch(() => {});
  if (shell.readEditionTier) {
    void shell.readEditionTier().then(tier => {
      if (tier) hud.setEditionBadge(tier);
    }).catch(() => {});
  }
  const journals = createJournals(live.deliverables, schedule);
  // Keep a minimal hidden placeholder until the first payroll/desk open so cold start neither loads ./drawers nor builds drawer DOM.
  const drawerPlaceholder = document.createElement('section');
  drawerPlaceholder.className = 'w-drawer';
  drawerPlaceholder.hidden = true;
  drawerPlaceholder.tabIndex = -1;
  drawerPlaceholder.setAttribute('aria-labelledby', 'w-panel-name');
  let drawer: OfficeDrawer | null = null;
  let drawerLoadGen = 0;
  let drawerLoading = false;
  let drawerLoadError = false;
  let drawerFocusPending = false;
  function hideDrawer() {
    drawerLoadGen++;
    drawerLoading = false;
    drawerLoadError = false;
    drawerFocusPending = false;
    if (drawer) {
      drawer.hide();
    } else {
      drawerPlaceholder.hidden = true;
      drawerPlaceholder.removeAttribute('aria-busy');
      drawerPlaceholder.replaceChildren();
    }
  }
  function showDrawerPlaceholder(state: 'loading' | 'error') {
    if (drawer || disposed) return;
    drawerPlaceholder.hidden = false;
    if (state === 'loading') {
      drawerPlaceholder.setAttribute('aria-busy', 'true');
      const note = document.createElement('p');
      note.className = 'w-empty-note';
      note.textContent = t('common.loading');
      drawerPlaceholder.replaceChildren(note);
      return;
    }
    drawerPlaceholder.removeAttribute('aria-busy');
    const note = document.createElement('p');
    note.className = 'w-empty-note';
    note.setAttribute('role', 'status');
    note.textContent = t('world.brief.failed');
    const retry = createButton({
      label: t('world.brief.retry'),
      size: 'sm',
      variant: 'secondary',
      onClick: () => {
        if (disposed || (dockMode !== 'payroll' && dockMode !== 'desk')) return;
        drawerLoadError = false;
        renderActiveDrawer(now(), true);
      },
    });
    drawerPlaceholder.replaceChildren(note, ' ', retry);
  }
  function mountDrawer(factory: NonNullable<typeof createDrawer>): OfficeDrawer {
    const instance = factory({
      openConversation: (conversationId, title, projectPath) => {
        openDockedChat(conversationId, null, { title, projectPath });
      },
      openAttentionConversation: (item: AttentionItem) => {
        const cid = item.source.conversationId;
        if (!cid) return;
        if (item.source.guidanceId && item.source.turnId) {
          openDockedQuestion(cid, {
            turnId: item.source.turnId,
            ...(item.source.ordinal !== undefined ? { ordinal: item.source.ordinal } : {}),
            guidanceId: item.source.guidanceId,
          });
        } else {
          const turn = item.source.turnId
            ? {
                turnId: item.source.turnId,
                ...(item.source.ordinal !== undefined ? { ordinal: item.source.ordinal } : {}),
              }
            : null;
          openDockedChat(cid, turn, {
            title: item.source.scopeLabel || item.headline,
            projectPath: item.source.projectPath || '',
          });
        }
      },
      openPersonBrief: personId => open({ kind: 'person', id: personId }),
      openDocument: documentId => open({ kind: 'document', id: documentId }),
      newChat: () => startNewChatInOffice(),
      createProject: shell.createProject,
      openResources: shell.openResources,
      selectPayrollDate: date => {
        live.readPayroll?.(date);
        schedule();
      },
      refreshPayroll: () => {
        live.readPayroll?.(live.state.payrollDate || localIsoDate(now()));
        schedule();
      },
      refreshDesk: () => {
        live.readConversations?.();
        live.readActivity?.();
        live.readPayroll?.();
        void shell.attentionStore?.refresh(true);
        schedule();
      },
      onDeskTabChange: tab => {
        deskTab = tab;
        if (tab === 'inbox') void shell.attentionStore?.refresh(true);
        if (tab === 'sessions') live.readConversations?.();
        if (tab === 'harness') live.readActivity?.();
        schedule();
      },
      onFilterChange: filter => {
        deskFilter = filter;
        schedule();
      },
      openAllFailures: () => openAttentionInbox({ tab: 'failures' }),
      attentionStore: shell.attentionStore,
    });
    drawer = instance;
    if (drawerPlaceholder.parentNode) drawerPlaceholder.replaceWith(instance.element);
    drawerPlaceholder.replaceChildren();
    return instance;
  }
  function ensureDrawer(focusOnReady = false): OfficeDrawer | null {
    if (disposed) return null;
    if (drawer) return drawer;
    if (createDrawer) {
      drawerLoadGen++;
      drawerLoading = false;
      drawerLoadError = false;
      return mountDrawer(createDrawer);
    }
    if (focusOnReady) drawerFocusPending = true;
    if (drawerLoading || drawerLoadError) return null;
    const ticket = ++drawerLoadGen;
    drawerLoading = true;
    showDrawerPlaceholder('loading');
    void import('./drawers').then(({ createOfficeDrawer }) => {
      createDrawer = createOfficeDrawer;
      if (ticket !== drawerLoadGen || disposed || (dockMode !== 'payroll' && dockMode !== 'desk')) {
        if (ticket === drawerLoadGen) {
          drawerLoading = false;
          drawerFocusPending = false;
        }
        return;
      }
      drawerLoading = false;
      drawerLoadError = false;
      const shouldFocus = drawerFocusPending;
      drawerFocusPending = false;
      mountDrawer(createOfficeDrawer);
      renderActiveDrawer(now(), shouldFocus);
      schedule();
    }).catch(error => {
      if (ticket !== drawerLoadGen || disposed) return;
      drawerLoading = false;
      drawerLoadError = true;
      drawerFocusPending = false;
      console.warn('[World] office drawer unavailable', error);
      if (dockMode === 'payroll' || dockMode === 'desk') {
        showDrawerPlaceholder('error');
      }
    });
    return null;
  }

  // Keep minimal hidden placeholders until the first brief/chat/payroll/desk open so cold start neither loads ./panel nor builds header DOM.
  const panelHeadPlaceholder = document.createElement('header');
  panelHeadPlaceholder.className = 'w-panel-head';
  panelHeadPlaceholder.hidden = true;
  panelHeadPlaceholder.setAttribute('role', 'region');
  panelHeadPlaceholder.setAttribute('aria-labelledby', 'w-panel-name');
  const panelBodyPlaceholder = document.createElement('section');
  panelBodyPlaceholder.className = 'w-brief';
  panelBodyPlaceholder.hidden = true;
  panelBodyPlaceholder.tabIndex = -1;
  panelBodyPlaceholder.setAttribute('aria-labelledby', 'w-panel-name');
  type PendingPanel =
    | { kind: 'brief'; personId: string; viewMode: 'brief' | 'chat'; expandTasks: boolean; documentId?: string; focus: boolean }
    | { kind: 'custom'; spec: CustomHeaderSpec };
  let panelInstance: Panel | null = null;
  let panelLoadGen = 0;
  let panelLoading = false;
  let panelLoadError = false;
  let pendingPanel: PendingPanel | null = null;
  const panelHead = () => (panelInstance ? panelInstance.head : panelHeadPlaceholder);
  const panelBody = () => (panelInstance ? panelInstance.body : panelBodyPlaceholder);
  const panel = {
    isOpen: () => (panelInstance ? panelInstance.isOpen() : false),
    person: (): string | null => (panelInstance ? panelInstance.person() || null : null),
    setWide(wide: boolean) {
      panelInstance?.setWide(wide);
    },
    hide() {
      panelLoadGen++;
      panelLoading = false;
      panelLoadError = false;
      pendingPanel = null;
      briefVersion = null;
      if (panelInstance) {
        panelInstance.hide();
      } else {
        panelHeadPlaceholder.hidden = true;
        panelHeadPlaceholder.removeAttribute('aria-busy');
        panelHeadPlaceholder.replaceChildren();
        panelBodyPlaceholder.hidden = true;
        panelBodyPlaceholder.removeAttribute('aria-busy');
        delete panelBodyPlaceholder.dataset.document;
        panelBodyPlaceholder.replaceChildren();
      }
    },
  };
  function showPanelPlaceholder(state: 'loading' | 'error') {
    if (panelInstance || disposed || !pendingPanel) return;
    const titleText = pendingPanel.kind === 'custom'
      ? pendingPanel.spec.title
      : personOf(pendingPanel.personId)?.name || t('common.loading');
    const showBody = pendingPanel.kind === 'brief' && pendingPanel.viewMode === 'brief';
    panelHeadPlaceholder.hidden = false;
    const titles = document.createElement('div');
    titles.className = 'w-panel-titles';
    const heading = document.createElement('h2');
    heading.id = 'w-panel-name';
    heading.textContent = titleText;
    titles.append(heading);
    const actions = document.createElement('div');
    actions.className = 'w-panel-actions';
    const closeBtn = createButton({
      label: t('world.panel.close'),
      size: 'sm',
      variant: 'secondary',
      onClick: () => closePanel(),
    });
    closeBtn.classList.add('w-panel-close');
    if (state === 'loading') {
      panelHeadPlaceholder.setAttribute('aria-busy', 'true');
      actions.append(closeBtn);
      panelHeadPlaceholder.replaceChildren(titles, actions);
      if (showBody) {
        panelBodyPlaceholder.hidden = false;
        panelBodyPlaceholder.setAttribute('aria-busy', 'true');
        const note = document.createElement('p');
        note.className = 'w-empty-note';
        note.textContent = t('common.loading');
        panelBodyPlaceholder.replaceChildren(note);
      } else {
        panelBodyPlaceholder.hidden = true;
        panelBodyPlaceholder.removeAttribute('aria-busy');
        panelBodyPlaceholder.replaceChildren();
      }
      return;
    }
    panelHeadPlaceholder.removeAttribute('aria-busy');
    const makeRetry = () => createButton({
      label: t('world.brief.retry'),
      size: 'sm',
      variant: 'secondary',
      onClick: () => {
        if (disposed || !pendingPanel || dockMode === 'closed') return;
        panelLoadError = false;
        ensurePanel();
      },
    });
    if (showBody) {
      actions.append(closeBtn);
      panelHeadPlaceholder.replaceChildren(titles, actions);
      panelBodyPlaceholder.hidden = false;
      panelBodyPlaceholder.removeAttribute('aria-busy');
      const note = document.createElement('p');
      note.className = 'w-empty-note';
      note.setAttribute('role', 'status');
      note.textContent = t('world.brief.failed');
      panelBodyPlaceholder.replaceChildren(note, ' ', makeRetry());
    } else {
      const note = document.createElement('p');
      note.className = 'w-panel-line';
      note.setAttribute('role', 'status');
      note.textContent = t('world.brief.failed');
      titles.append(note);
      actions.append(makeRetry(), closeBtn);
      panelHeadPlaceholder.replaceChildren(titles, actions);
      panelBodyPlaceholder.hidden = true;
      panelBodyPlaceholder.removeAttribute('aria-busy');
      panelBodyPlaceholder.replaceChildren();
    }
  }
  function mountPanel(factory: PanelBundle['createPanel']): Panel {
    const instance = factory({
      close: () => closePanel(),
      conversation: turn => {
        const id = panel.person() || activeConvId;
        if (id) shell.openConversation(id, turn);
      },
      answerPorts: decision => shell.answerPorts(decision.conversationId, decision.turn.turnId),
      answerInChat: decision => {
        if (shell.openDockedQuestion && canDockChat) {
          openDockedQuestion(decision.conversationId, { ...decision.turn, guidanceId: decision.guidanceId });
        } else {
          shell.openQuestion(decision.conversationId, { ...decision.turn, guidanceId: decision.guidanceId });
        }
      },
      answered: decision => { answered.add(answerKey(decision.conversationId, decision.guidanceId)); schedule(); },
      open: item => { deliverables.open(item); },
      downloadUrl: artifactId => shell.downloadUrl(artifactId),
      more: () => { if (activeJournal) journals.more(activeJournal.id, activeJournal.path); },
      retry: () => { if (activeJournal) journals.retry(activeJournal.id, activeJournal.path); },
      cancel: () => { if (activeJournal) journals.cancel(activeJournal.id, activeJournal.path); },
      confirmDefault: decision => shell.confirmDefault(decision.conversationId, decision.guidanceId),
      reviveBoard: shell.reviveBoard
        ? async req => {
            const result = await shell.reviveBoard!(req);
            live.refreshTeamProgress?.(req.path);
            return result;
          }
        : undefined,
      archiveLimits: shell.archiveLimits
        ? async projectPath => {
            const result = await shell.archiveLimits!(projectPath);
            live.refreshTeamProgress?.(projectPath);
            return result;
          }
        : undefined,
      openAttentionItem: target => openAttentionInbox(target),
      setViewMode: canDockChat
        ? mode => {
            const id = panel.person();
            if (!id) return;
            if (mode === 'chat') openDockedChat(id, null);
            else switchPersonToBrief(id);
          }
        : undefined,
      openPayroll: () => openPayrollDrawer(),
      openDesk: tab => openDeskDrawer(tab || 'sessions', 'all'),
      openProjectBrain: shell.openProjectBrain
        ? () => shell.openProjectBrain?.(activeConvProjectPath || undefined)
        : undefined,
      toggleDebug: shell.toggleDebug,
      toggleWide: shell.setDockWide ? () => toggleWide() : undefined,
    });
    panelInstance = instance;
    if (panelHeadPlaceholder.parentNode) panelHeadPlaceholder.replaceWith(instance.head);
    if (panelBodyPlaceholder.parentNode) panelBodyPlaceholder.replaceWith(instance.body);
    panelHeadPlaceholder.replaceChildren();
    panelBodyPlaceholder.replaceChildren();
    return instance;
  }
  function flushPendingPanel(instance: Panel) {
    const pending = pendingPanel;
    pendingPanel = null;
    if (!pending || disposed || dockMode === 'closed') return;
    if (pending.kind === 'custom') {
      instance.renderCustomHeader(pending.spec);
      instance.setWide(dockWide);
    } else {
      const result = showBrief(pending.personId, true, pending.viewMode, pending.expandTasks);
      if (!result.found) {
        closePanel();
        return;
      }
      if (pending.viewMode === 'brief') {
        if (pending.documentId) instance.body.dataset.document = pending.documentId;
        else delete instance.body.dataset.document;
      }
      instance.setWide(dockWide);
      if (pending.focus) instance.focus();
    }
    syncInsets();
    schedule();
  }
  function ensurePanel(): Panel | null {
    if (disposed) return null;
    if (panelInstance) return panelInstance;
    if (panelBundle) {
      panelLoadGen++;
      panelLoading = false;
      panelLoadError = false;
      return mountPanel(panelBundle.createPanel);
    }
    if (panelLoading) {
      showPanelPlaceholder('loading');
      return null;
    }
    if (panelLoadError) return null;
    const ticket = ++panelLoadGen;
    panelLoading = true;
    showPanelPlaceholder('loading');
    void loadPanelBundle().then(bundle => {
      if (ticket === panelLoadGen) panelLoading = false;
      if (ticket !== panelLoadGen || disposed || dockMode === 'closed' || !pendingPanel) {
        return;
      }
      panelLoadError = false;
      const instance = panelInstance || mountPanel(bundle.createPanel);
      flushPendingPanel(instance);
    }).catch(error => {
      if (ticket !== panelLoadGen || disposed) return;
      panelLoading = false;
      panelLoadError = true;
      console.warn('[World] person panel unavailable', error);
      if (dockMode !== 'closed') {
        showPanelPlaceholder('error');
      }
    });
    return null;
  }
  function renderPanelCustomHeader(spec: CustomHeaderSpec) {
    if (disposed) return;
    panelLoadError = false;
    pendingPanel = { kind: 'custom', spec };
    const target = ensurePanel();
    if (!target) return;
    pendingPanel = null;
    target.renderCustomHeader(spec);
  }

  // Subtle bottom-left floating camera & motion controls over the floor
  const controls = document.createElement('div');
  controls.className = 'w-stage-controls';
  controls.setAttribute('role', 'toolbar');
  controls.setAttribute('aria-label', t('world.stage.controls'));
  const makeCtrl = (label: string, title: string, attr: string, onClick: () => void) => {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'w-stage-ctrl';
    btn.textContent = label;
    btn.title = title;
    btn.setAttribute('aria-label', title);
    btn.dataset[attr] = '';
    btn.addEventListener('click', onClick);
    controls.append(btn);
    return btn;
  };
  let motionPaused = false;
  makeCtrl('−', t('world.stage.zoomOut'), 'worldZoomOut', () => scene.zoomOut?.());
  resetViewBtn = makeCtrl('1:1', t('world.stage.resetView'), 'worldResetView', () => scene.resetView?.());
  makeCtrl('+', t('world.stage.zoomIn'), 'worldZoomIn', () => scene.zoomIn?.());
  marqueeBtn = makeCtrl('', t('world.stage.marquee'), 'worldMarqueeToggle', () => setMarqueeActive(!marqueeActive));
  marqueeBtn.innerHTML = iconHtml('target');
  marqueeBtn.setAttribute('aria-pressed', 'false');
  const motionBtn = makeCtrl('', t('world.stage.pauseMotion'), 'worldMotionToggle', () => {
    motionPaused = !motionPaused;
    scene.setMotionPaused?.(motionPaused);
    motionBtn.innerHTML = iconHtml(motionPaused ? 'play' : 'clock');
    const nextTitle = t(motionPaused ? 'world.stage.resumeMotion' : 'world.stage.pauseMotion');
    motionBtn.title = nextTitle;
    motionBtn.setAttribute('aria-label', nextTitle);
    motionBtn.setAttribute('aria-pressed', String(motionPaused));
  });
  motionBtn.innerHTML = iconHtml('clock');
  motionBtn.setAttribute('aria-pressed', 'false');

  // Compact floating bar shown when marquee box-select captures one or more office members.
  const marqueeBar = document.createElement('div');
  marqueeBar.className = 'w-marquee-bar';
  marqueeBar.setAttribute('role', 'region');
  marqueeBar.setAttribute('aria-label', t('world.stage.marquee'));
  marqueeBar.hidden = true;

  // Level-2 Room Interior breadcrumb bar (top-left over the canvas, hidden in Company Map mode).
  const roomBar = document.createElement('div');
  roomBar.className = 'w-room-bar';
  roomBar.setAttribute('role', 'navigation');
  roomBar.setAttribute('aria-label', t('world.room.navLabel'));
  roomBar.hidden = true;

  // Compact bottom-center Map / Room Switcher dock (always lets the user jump between Overview Map, floors, and studios).
  const roomSwitcher = document.createElement('nav');
  roomSwitcher.className = 'w-room-switcher';
  roomSwitcher.setAttribute('aria-label', t('world.room.switcherLabel'));
  roomSwitcher.hidden = true;

  let lastRoomNavSig = '';

  function currentViewMode(): OfficeViewMode {
    return scene.viewMode?.() ?? { kind: 'map', floor: 0 };
  }

  function enterRoom(key: string) {
    if (disposed || !office) return;
    const team = office.teams.find(each => each.key === key && each.kind !== 'watchdog');
    if (!team) return;
    live.ensureTeamDetails?.(team.key);
    scene.enterRoom?.(team.key);
    renderRoomNav();
    schedule();
  }

  function exitRoom() {
    if (disposed) return;
    if (incidentRoomKey && dockMode === 'desk') {
      incidentRoomKey = '';
      closePanel();
    }
    scene.exitRoom?.();
    renderRoomNav();
    schedule();
  }

  function setMapFloor(floor: number) {
    if (disposed) return;
    scene.setFloor?.(floor);
    renderRoomNav();
    schedule();
  }

  function renderRoomNav() {
    if (!office) {
      roomBar.hidden = true;
      roomSwitcher.hidden = true;
      return;
    }
    const mode = currentViewMode();
    const projectTeams = office.teams.filter(team => team.kind === 'project');
    const navigableTeams = office.teams.filter(team => team.kind !== 'watchdog');
    const floors = mapFloorCount(projectTeams.length);
    const activeFloor = mode.kind === 'map' ? (mode.floor ?? 0) : 0;

    const sig = [
      mode.kind,
      mode.kind === 'room' ? mode.key : String(activeFloor),
      String(floors),
      ...navigableTeams.map(team => `${team.key}:${team.name}:${team.color}:${team.workers.length}:${team.lead.state}:${team.lead.emphasis ?? ''}:${team.failedWorkers ?? 0}:${Math.round((team.wageCny ?? 0) * 100)}`),
    ].join('|');
    if (sig === lastRoomNavSig) return;
    lastRoomNavSig = sig;

    // 1. Top-left Room Breadcrumb Bar (Room Interior mode only)
    if (mode.kind === 'room') {
      const team = navigableTeams.find(each => each.key === mode.key);
      if (team) {
        roomBar.hidden = false;
        const backBtn = document.createElement('button');
        backBtn.type = 'button';
        backBtn.className = 'w-room-back';
        backBtn.dataset.worldExitRoom = '';
        backBtn.textContent = t('world.room.exit');
        backBtn.addEventListener('click', () => exitRoom());

        const titleWrap = document.createElement('div');
        titleWrap.className = 'w-room-title';
        const dot = document.createElement('i');
        dot.className = 'w-room-dot';
        dot.style.background = team.color;
        const nameEl = document.createElement('b');
        nameEl.textContent = team.kind === 'router' ? team.lead.name : team.name;
        titleWrap.append(dot, nameEl);

        const activeCount = team.workers.filter(w => w.state === 'working').length;
        const meta = document.createElement('span');
        meta.className = 'w-room-meta';
        meta.textContent = activeCount > 0
          ? t('world.hud.working', { count: activeCount })
          : t('world.room.restingEmpty');

        const leadBtn = document.createElement('button');
        leadBtn.type = 'button';
        leadBtn.className = 'w-room-pill-btn';
        leadBtn.textContent = t('world.payroll.inspectLead');
        leadBtn.addEventListener('click', () => open({ kind: 'person', id: team.lead.id }));

        const nodes: HTMLElement[] = [backBtn, titleWrap, meta, leadBtn];
        const failed = team.failedWorkers ?? 0;
        if (failed > 0) {
          const incBtn = document.createElement('button');
          incBtn.type = 'button';
          incBtn.className = 'w-room-pill-btn w-room-pill-danger';
          incBtn.dataset.worldRoomIncidents = team.key;
          incBtn.textContent = t('world.room.incidentBadge', { count: failed });
          incBtn.addEventListener('click', () => openRoomIncidentsDrawer(team.key));
          nodes.push(incBtn);
        }
        roomBar.replaceChildren(...nodes);
      } else {
        roomBar.hidden = true;
      }
    } else {
      roomBar.hidden = true;
    }

    // 2. Bottom-center compact Map / Room Switcher Dock
    if (!projectTeams.length) {
      roomSwitcher.hidden = true;
      roomSwitcher.replaceChildren();
      return;
    }
    roomSwitcher.hidden = false;
    const pills: HTMLElement[] = [];

    const mapBtn = document.createElement('button');
    mapBtn.type = 'button';
    mapBtn.className = 'w-switcher-btn w-switcher-map';
    mapBtn.dataset.worldSwitcherMap = '';
    mapBtn.dataset.active = String(mode.kind === 'map');
    mapBtn.textContent = t('world.room.mapButton');
    mapBtn.addEventListener('click', () => exitRoom());
    pills.push(mapBtn);

    if (mode.kind === 'map' && floors > 1) {
      for (let f = 0; f < floors; f += 1) {
        const floorBtn = document.createElement('button');
        floorBtn.type = 'button';
        floorBtn.className = 'w-switcher-btn w-switcher-floor';
        floorBtn.dataset.worldFloor = String(f);
        floorBtn.dataset.active = String(activeFloor === f);
        floorBtn.textContent = `${f + 1}F`;
        floorBtn.addEventListener('click', () => setMapFloor(f));
        pills.push(floorBtn);
      }
    }

    const sep = document.createElement('span');
    sep.className = 'w-switcher-sep';
    sep.setAttribute('aria-hidden', 'true');
    pills.push(sep);

    for (const team of projectTeams) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'w-switcher-btn';
      btn.dataset.worldRoom = team.key;
      btn.dataset.active = String(mode.kind === 'room' && mode.key === team.key);
      const dot = document.createElement('i');
      dot.className = 'w-switcher-dot';
      dot.style.background = team.color;
      const label = document.createElement('span');
      label.textContent = team.name;
      btn.append(dot, label);
      const workingCount = team.workers.filter(w => w.state === 'working').length;
      if (team.lead.emphasis === 'decision') {
        const badge = document.createElement('em');
        badge.className = 'w-switcher-badge';
        badge.dataset.tone = 'decision';
        badge.textContent = '?';
        btn.append(badge);
      } else if (workingCount > 0) {
        const badge = document.createElement('em');
        badge.className = 'w-switcher-badge';
        badge.dataset.tone = 'good';
        badge.textContent = String(workingCount);
        btn.append(badge);
      } else if ((team.failedWorkers ?? 0) > 0) {
        const badge = document.createElement('em');
        badge.className = 'w-switcher-badge';
        badge.dataset.tone = 'bad';
        badge.textContent = `!${team.failedWorkers}`;
        btn.append(badge);
      }
      btn.addEventListener('click', () => enterRoom(team.key));
      pills.push(btn);
    }
    roomSwitcher.replaceChildren(...pills);
  }

  function renderMarqueeBar() {
    if (!office || !marqueeIds.length) {
      marqueeBar.hidden = true;
      marqueeBar.replaceChildren();
      return;
    }
    const members = marqueeIds.map(id => office!.people.get(id)).filter((p): p is Person => Boolean(p));
    if (!members.length) {
      marqueeBar.hidden = true;
      marqueeBar.replaceChildren();
      return;
    }
    marqueeBar.hidden = false;
    const count = document.createElement('span');
    count.className = 'w-marquee-count';
    count.textContent = t('world.stage.selectedCount', { count: members.length });
    const list = document.createElement('div');
    list.className = 'w-marquee-chips';
    for (const person of members) {
      const teamColor = office.teams.find(each => each.key === person.team)?.color || '#d9b25f';
      const item = document.createElement('div');
      item.className = 'w-marquee-item';
      const briefBtn = document.createElement('button');
      briefBtn.type = 'button';
      briefBtn.className = 'w-marquee-chip';
      const dot = document.createElement('i');
      dot.className = 'w-marquee-dot';
      dot.style.background = teamColor;
      const label = document.createElement('span');
      label.textContent = person.name;
      briefBtn.append(dot, label);
      briefBtn.addEventListener('click', () => open({ kind: 'person', id: person.id }));
      item.append(briefBtn);
      if (canDockChat) {
        const chatBtn = document.createElement('button');
        chatBtn.type = 'button';
        chatBtn.className = 'w-marquee-chat';
        chatBtn.innerHTML = iconHtml('messageSquare');
        chatBtn.title = t('world.panel.openChat');
        chatBtn.setAttribute('aria-label', `${person.name} · ${t('world.panel.openChat')}`);
        chatBtn.addEventListener('click', () => openDockedChat(person.id, null));
        item.append(chatBtn);
      }
      list.append(item);
    }
    const clearBtn = document.createElement('button');
    clearBtn.type = 'button';
    clearBtn.className = 'w-marquee-clear';
    clearBtn.innerHTML = iconHtml('x');
    clearBtn.title = t('world.stage.clearSelection');
    clearBtn.setAttribute('aria-label', t('world.stage.clearSelection'));
    clearBtn.addEventListener('click', () => {
      marqueeIds = [];
      scene.clearMarquee?.();
      renderMarqueeBar();
    });
    marqueeBar.replaceChildren(count, list, clearBtn);
  }

  function handleStageShortcut(key: string): boolean {
    if (key === 'm' || key === 'M') {
      setMarqueeActive(!marqueeActive);
      return true;
    }
    if (key === '/') {
      openDeskDrawer('sessions', 'all');
      return true;
    }
    if (key === 'f' || key === 'F') {
      if (!office) return false;
      const actionReq = shell.attentionStore?.getState().counts.actionRequired ?? 0;
      if (actionReq > 0 || office.attention.decisions.length) handleChipClick('decisions');
      else if ([...office.people.values()].some(p => p.emphasis === 'exception')) handleChipClick('exceptions');
      else handleChipClick('working');
      return true;
    }
    if (key >= '1' && key <= '9' && office) {
      const index = Number(key) - 1;
      const rooms = office.teams.filter(team => team.kind === 'project');
      const team = rooms[index];
      if (!team) return false;
      enterRoom(team.key);
      return true;
    }
    return false;
  }

  const empty = document.createElement('div');
  empty.className = 'w-empty';
  let activatingOffice = false;
  const emptyProps = (visible: boolean, loadFailed: boolean) => ({
    visible,
    loadFailed,
    activating: activatingOffice,
    title: t(loadFailed ? 'leadOffice.readFailed' : 'world.title'),
    subtitle: loadFailed ? undefined : t('world.empty.subtitle'),
    classicLabel: t('world.hud.classic'),
    retryLabel: t('world.brief.retry'),
    activateLabel: shell.activateOffice ? t('world.empty.activateOffice') : undefined,
    activatingLabel: shell.activateOffice ? t('world.empty.activating') : undefined,
    openPaperLabel: shell.openPaper ? t('world.empty.openPaper') : undefined,
    connectSubsLabel: shell.openSubscriptions ? t('world.empty.connectSubs') : undefined,
  });
  const emptySurface = mountWorldEmptySurface(
    empty,
    emptyProps(false, false),
    {
      onClassic: () => shell.classic(),
      onRetry: () => live.retryDiscovery(),
      onActivate: shell.activateOffice
        ? async () => {
            activatingOffice = true;
            emptySurface.update(emptyProps(Boolean(live.state.error), live.state.error === 'load-failed'));
            try {
              await shell.activateOffice?.();
            } finally {
              activatingOffice = false;
              emptySurface.update(emptyProps(Boolean(live.state.error), live.state.error === 'load-failed'));
            }
          }
        : undefined,
      onOpenPaper: shell.openPaper ? () => shell.openPaper?.() : undefined,
      onConnectSubs: shell.openSubscriptions ? () => shell.openSubscriptions?.() : undefined,
    },
  );
  // The office's loading card: what share of its first reads has answered, over the already painted floor.
  const loader = document.createElement('div');
  loader.className = 'w-loader';
  const loaderTitle = document.createElement('b');
  loaderTitle.setAttribute('role', 'status');
  loaderTitle.textContent = t('world.loading.title');
  const loaderBar = document.createElement('i');
  loaderBar.setAttribute('aria-hidden', 'true');
  const loaderCount = document.createElement('span');
  const factsAction = createButton({ label: t('common.cancel'), size: 'sm', variant: 'secondary', onClick: () => {
    if (live.state.factsStatus === 'loading') live.cancelFacts(); else live.retryFacts();
  } });
  factsAction.classList.add('w-loader-action');
  factsAction.dataset.officeFactsAction = '';
  loader.append(loaderTitle, loaderBar, loaderCount);
  stage.append(scene.element, roomBar, marqueeBar, controls, roomSwitcher, empty, loader);
  root.append(hud.element, stage, panelHeadPlaceholder, panelBodyPlaceholder, drawerPlaceholder);

  function schedule() { if (!frame) frame = requestAnimationFrame(render); }

  /** The docked column lies over the right of the floor: the camera keeps its scale and frames what stays
   * visible. A column that covers the whole floor (narrow windows) hides it, so the view is left as it was. */
  function syncInsets() {
    const head = panelHead();
    if (head.hidden) {
      scene.setInsets({ top: 0, right: 0, bottom: 0, left: 0 });
      return;
    }
    const box = stage.getBoundingClientRect();
    const edge = head.getBoundingClientRect().left;
    scene.setInsets({ top: 0, right: edge > box.left ? Math.max(0, box.right - edge) : 0, bottom: 0, left: 0 });
  }
  function dock(mode: ConversationDock) {
    const prev = dockMode;
    dockMode = mode;
    if (prev !== 'chat' && mode === 'chat') shell.setChatSuspended?.(false);
    else if (prev === 'chat' && mode !== 'chat') shell.setChatSuspended?.(true);
    shell.dock(mode);
    syncInsets();
  }
  function toggleWide() {
    dockWide = !dockWide;
    shell.setDockWide?.(dockWide);
    panel.setWide(dockWide);
    syncInsets();
  }

  /** The panel's person: seated in the office, or any member of the team that owns the opened document. */
  let panelTeam = '';
  function personOf(personId: string): Person | null {
    const seated = office?.people.get(personId);
    if (seated) return seated;
    const input = inputs.get(panelTeam);
    return input ? memberPerson(input, personId, labels) : null;
  }

  /** The status chip reads only the projection's facts: an open owner question, an exception, a running attempt. */
  function identity(person: Person): PanelIdentity {
    const team = office?.teams.find(each => each.key === person.team);
    const tone = person.emphasis || person.state;
    const isFailedWorker = person.assignment?.status === 'failed' && person.state !== 'working';
    const isBlocked = !person.emphasis && person.state === 'waiting' && person.assignment?.status === 'blocked';
    const state = t(tone === 'decision' ? 'world.state.asking'
      : isFailedWorker ? 'world.state.failed'
      : tone === 'exception' ? 'world.state.exception'
      : isBlocked ? 'world.state.blocked'
      : tone === 'working' ? 'world.state.working' : tone === 'waiting' ? 'world.state.waiting' : 'world.state.idle');
    const isLead = person.role !== 'worker';
    return {
      team: person.role === 'worker' ? team?.name || '' : '',
      color: team?.color || '#d9b25f',
      state,
      tone,
      wageCny: person.wageCny,
      cacheSavingsCny: person.cacheSavingsCny,
      primaryModel: person.primaryModel,
      harness: person.harness,
      isProject: team?.kind === 'project',
      ...(isLead && team?.queueDepth ? { queueDepth: team.queueDepth } : {}),
      ...(isLead && team?.failedWorkers ? { failedWorkers: team.failedWorkers } : {}),
      ...(isLead && team?.dirtyCheckout ? { dirtyCheckout: true } : {}),
    };
  }

  let panelFocus: DeskDocument['ref'] | undefined;
  let activeJournal: { id: string; path: string } | undefined;
  let briefVersion: {
    viewMode: 'brief' | 'chat';
    personId: string;
    personName: string;
    personDetail: string;
    personState: string;
    personEmphasis: string;
    personWage: number;
    teamQueueDepth: number;
    teamFailedWorkers: number;
    teamDirtyCheckout: boolean;
    teamPage: TeamInput['team'] | undefined;
    assignments: TeamInput['assignments'] | undefined;
    progress: TeamInput['progress'] | undefined;
    reports: TeamInput['reports'] | undefined;
    questions: TeamInput['questions'] | undefined;
    reportsDenied: boolean;
    focus: DeskDocument['ref'] | undefined;
    journalItems: ReadonlyArray<unknown>;
    journalStatus: string;
    minuteBucket: number;
  } | null = null;
  /** Repaints the brief only when what it shows changed, so reading, focus and selection survive live updates. */
  function showBrief(personId: string, force = false, viewMode: 'brief' | 'chat' = 'brief', expandTasks = false): { found: boolean; painted: boolean } {
    const person = personOf(personId);
    if (!person) return { found: false, painted: false };
    live.ensureTeamDetails?.(person.team);
    const teamInput = inputs.get(person.team);
    const path = teamInput?.reports?.projectPath || person.team;
    if (viewMode === 'brief') {
      if (activeJournal && (activeJournal.id !== personId || activeJournal.path !== path)) {
        journals.close(activeJournal.id, activeJournal.path);
      }
      activeJournal = { id: personId, path };
    }
    const journal = journals.get(personId, path);
    const target = ensurePanel();
    if (!target || !panelBundle) return { found: true, painted: false };
    pendingPanel = null;
    const minuteBucket = Math.floor(now() / 60_000);
    const reportsDenied = Boolean(teamInput?.reportsDenied);
    const teamObj = office?.teams.find(each => each.key === person.team);
    const nextVersion = {
      viewMode,
      personId: person.id,
      personName: person.name,
      personDetail: person.detail,
      personState: person.state,
      personEmphasis: String(person.emphasis || ''),
      personWage: person.wageCny ?? 0,
      teamQueueDepth: teamObj?.queueDepth ?? 0,
      teamFailedWorkers: teamObj?.failedWorkers ?? 0,
      teamDirtyCheckout: Boolean(teamObj?.dirtyCheckout),
      teamPage: teamInput?.team,
      assignments: teamInput?.assignments,
      progress: teamInput?.progress,
      reports: teamInput?.reports,
      questions: teamInput?.questions,
      reportsDenied,
      focus: panelFocus,
      journalItems: journal.items,
      journalStatus: String(journal.status || ''),
      minuteBucket,
    };
    if (
      !force
      && briefVersion
      && briefVersion.viewMode === nextVersion.viewMode
      && briefVersion.personId === nextVersion.personId
      && briefVersion.personName === nextVersion.personName
      && briefVersion.personDetail === nextVersion.personDetail
      && briefVersion.personState === nextVersion.personState
      && briefVersion.personEmphasis === nextVersion.personEmphasis
      && briefVersion.personWage === nextVersion.personWage
      && briefVersion.teamQueueDepth === nextVersion.teamQueueDepth
      && briefVersion.teamFailedWorkers === nextVersion.teamFailedWorkers
      && briefVersion.teamDirtyCheckout === nextVersion.teamDirtyCheckout
      && briefVersion.teamPage === nextVersion.teamPage
      && briefVersion.assignments === nextVersion.assignments
      && briefVersion.progress === nextVersion.progress
      && briefVersion.reports === nextVersion.reports
      && briefVersion.questions === nextVersion.questions
      && briefVersion.reportsDenied === nextVersion.reportsDenied
      && briefVersion.focus === nextVersion.focus
      && briefVersion.journalItems === nextVersion.journalItems
      && briefVersion.journalStatus === nextVersion.journalStatus
      && briefVersion.minuteBucket === nextVersion.minuteBucket
    ) {
      return { found: true, painted: false };
    }
    briefVersion = nextVersion;
    // A report denial removes the report projection itself; the separate
    // deliverables read may still hold its old report row until a fresh read.
    const visibleJournal = reportsDenied && journal.items.some(item => item.kind === 'report')
      ? { ...journal, items: journal.items.filter(item => item.kind !== 'report') }
      : journal;
    const brief = panelBundle.projectBrief(person, teamInput, now(), panelFocus, visibleJournal);
    const who = identity(person);
    if (expandTasks) target.expandTasks();
    target.render(brief, who, now(), viewMode);
    return { found: true, painted: true };
  }

  function switchPersonToBrief(personId: string) {
    if (disposed || !personOf(personId)) return;
    hideDrawer();
    activeConvId = personId;
    panelLoadError = false;
    pendingPanel = { kind: 'brief', personId, viewMode: 'brief', expandTasks: false, focus: true };
    if (!showBrief(personId, true, 'brief').found) return;
    panel.setWide(dockWide);
    dock('brief');
    scene.select(personId);
    panelInstance?.focus();
    schedule();
  }

  function openDockedChat(
    conversationId: string,
    turn: TurnRef | null,
    meta?: { title?: string; projectPath?: string },
  ) {
    if (disposed) return;
    if (!canDockChat) {
      shell.openConversation(conversationId, turn);
      return;
    }
    hideDrawer();
    activeConvId = conversationId;
    const person = personOf(conversationId);
    const team = person ? office?.teams.find(each => each.key === person.team) : undefined;
    activeConvProjectPath = meta?.projectPath ?? (team?.kind === 'project' ? team.key : '');
    activeConvTitle = meta?.title || person?.name || conversationId;
    if (person) {
      panelTeam = person.team;
      panelLoadError = false;
      pendingPanel = { kind: 'brief', personId: conversationId, viewMode: 'chat', expandTasks: false, focus: false };
      showBrief(conversationId, true, 'chat');
      scene.select(conversationId);
    } else {
      const staffPay = lastPayrollIndex?.byPerson.get(conversationId);
      renderPanelCustomHeader({
        id: conversationId,
        title: activeConvTitle,
        subtitle: activeConvProjectPath ? activeConvProjectPath.split(/[\\/]/).pop() || activeConvProjectPath : t('world.payroll.personalDept'),
        icon: 'messageSquare',
        wageCny: staffPay?.costCny,
        kind: 'chat',
        showProjectBrain: Boolean(activeConvProjectPath),
      });
      scene.select(null);
    }
    panel.setWide(dockWide);
    dock('chat');
    shell.openDockedConversation?.(conversationId, turn);
    schedule();
  }

  function openDockedQuestion(
    conversationId: string,
    question: { turnId: string; ordinal?: number; guidanceId: string },
  ) {
    if (disposed) return;
    if (!canDockChat || !shell.openDockedQuestion) {
      shell.openQuestion(conversationId, question);
      return;
    }
    hideDrawer();
    activeConvId = conversationId;
    const person = personOf(conversationId);
    const team = person ? office?.teams.find(each => each.key === person.team) : undefined;
    activeConvProjectPath = team?.kind === 'project' ? team.key : '';
    if (person) {
      panelTeam = person.team;
      panelLoadError = false;
      pendingPanel = { kind: 'brief', personId: conversationId, viewMode: 'chat', expandTasks: false, focus: false };
      showBrief(conversationId, true, 'chat');
      scene.select(conversationId);
    } else {
      renderPanelCustomHeader({
        id: conversationId,
        title: conversationId,
        subtitle: t('world.brief.decisions'),
        icon: 'messageCircle',
        kind: 'chat',
      });
      scene.select(null);
    }
    panel.setWide(dockWide);
    dock('chat');
    shell.openDockedQuestion(conversationId, question);
    schedule();
  }

  function startNewChatInOffice() {
    if (disposed) return;
    if (!shell.startNewChat) {
      shell.classic();
      return;
    }
    hideDrawer();
    activeConvId = '';
    activeConvTitle = t('world.chat.newTitle');
    activeConvProjectPath = '';
    renderPanelCustomHeader({
      id: 'new-chat',
      title: t('world.chat.newTitle'),
      subtitle: t('world.chat.newSubtitle'),
      icon: 'messagePlus',
      kind: 'chat',
    });
    panel.setWide(dockWide);
    scene.select(null);
    dock('chat');
    shell.startNewChat();
    schedule();
  }

  function openPayrollDrawer() {
    if (disposed) return;
    incidentRoomKey = '';
    if (activeJournal) { journals.close(activeJournal.id, activeJournal.path); activeJournal = undefined; }
    scene.select(null);
    renderPanelCustomHeader({
      id: 'facility:payroll',
      title: t('world.payroll.title'),
      subtitle: t('world.payroll.subtitle'),
      icon: 'chart',
      color: '#d9b25f',
      wageCny: live.state.payroll?.company.costCny,
      kind: 'payroll',
    });
    panel.setWide(dockWide);
    dock('payroll');
    live.readPayroll?.(live.state.payrollDate || localIsoDate(now()));
    drawerLoadError = false;
    renderActiveDrawer(now(), true);
    schedule();
  }

  function openDeskDrawer(tab: DeskTab = 'sessions', filter: SessionsFilter = 'all', search?: string) {
    if (disposed) return;
    incidentRoomKey = '';
    pendingDeskSearch = typeof search === 'string' ? search : null;
    if (activeJournal) { journals.close(activeJournal.id, activeJournal.path); activeJournal = undefined; }
    scene.select(null);
    deskTab = tab;
    deskFilter = filter;
    renderPanelCustomHeader({
      id: 'facility:owner-desk',
      title: t('world.desk.title'),
      subtitle: t('world.desk.subtitle'),
      icon: 'inbox',
      color: '#c9a24a',
      kind: 'desk',
    });
    panel.setWide(dockWide);
    dock('desk');
    if (tab === 'inbox') void shell.attentionStore?.refresh(true);
    if (tab === 'submissions') refreshSubmissionHub?.(true);
    if (tab === 'sessions') live.readConversations?.();
    if (tab === 'harness') live.readActivity?.();
    live.readPayroll?.();
    drawerLoadError = false;
    renderActiveDrawer(now(), true);
    schedule();
  }

  function openRoomIncidentsDrawer(teamKey: string) {
    if (disposed || !office) return;
    const team = office.teams.find(each => each.key === teamKey);
    if (!team) return;
    live.ensureTeamDetails?.(team.key);
    if (activeJournal) { journals.close(activeJournal.id, activeJournal.path); activeJournal = undefined; }
    scene.select(null);
    incidentRoomKey = teamKey;
    const total = team.failedWorkers ?? team.failedIncidents?.length ?? 0;
    renderPanelCustomHeader({
      id: `room-incidents:${teamKey}`,
      title: t('world.incidents.title', { team: team.name }),
      subtitle: total > 0 ? t('world.room.incidents', { count: total }) : t('world.room.incidentsClean'),
      icon: 'alertTriangle',
      color: team.color,
      kind: 'desk',
    });
    panel.setWide(dockWide);
    dock('desk');
    drawerLoadError = false;
    renderActiveDrawer(now(), true);
    schedule();
  }

  function openAttentionInbox(target?: AttentionFocusTarget) {
    if (target) pendingInboxFocus = target;
    openDeskDrawer('inbox');
    if (target && drawer) {
      pendingInboxFocus = null;
      drawer.focusAttention(target);
    }
  }

  function toggleAttentionInbox() {
    if (dockMode === 'desk' && deskTab === 'inbox') {
      closePanel();
    } else {
      openAttentionInbox();
    }
  }

  function renderActiveDrawer(time: number, focus = false) {
    if (disposed || (dockMode !== 'payroll' && dockMode !== 'desk')) return;
    const target = ensureDrawer(focus);
    if (!target) return;
    if (dockMode === 'payroll') {
      const teamColors = new Map<string, string>();
      const teamNames = new Map<string, string>();
      for (const team of office?.teams ?? []) {
        const key = team.key.replace(/[\\/]+$/, '');
        teamColors.set(key, team.color);
        teamNames.set(key, team.name);
      }
      target.renderPayroll({
        payroll: live.state.payroll ?? null,
        status: live.state.payrollStatus ?? 'idle',
        date: live.state.payrollDate || localIsoDate(time),
        now: time,
        teamColors,
        teamNames,
      });
    } else if (incidentRoomKey) {
      const team = office?.teams.find(each => each.key === incidentRoomKey);
      if (team) {
        target.renderIncidents({
          team,
          incidents: team.failedIncidents ?? [],
          totalFailed: team.failedWorkers ?? team.failedIncidents?.length ?? 0,
          now: time,
        });
      }
    } else {
      if (pendingDeskSearch !== null) {
        target.setSearch(pendingDeskSearch);
        pendingDeskSearch = null;
      }
      target.renderDesk({
        tab: deskTab,
        filter: deskFilter,
        office,
        conversations: live.state.conversations ?? [],
        conversationsStatus: live.state.conversationsStatus ?? 'idle',
        payroll: lastPayrollIndex,
        activity: live.state.activity ?? null,
        attentionCount: shell.attentionStore?.getState().counts.actionRequired ?? 0,
        submissionsCount: submissionHubData?.all_papers.length ?? 0,
        now: time,
      });
      if (deskTab === 'inbox' && pendingInboxFocus) {
        const targetFocus = pendingInboxFocus;
        pendingInboxFocus = null;
        target.focusAttention(targetFocus);
      }
    }
    if (focus) target.focus();
  }

  function openFacility(facility: OfficeFacility) {
    if (facility === 'payroll') openPayrollDrawer();
    else if (facility === 'owner-desk') {
      const actionReq = shell.attentionStore?.getState().counts.actionRequired ?? 0;
      openDeskDrawer(actionReq > 0 ? 'inbox' : 'sessions', 'all');
    } else if (facility === 'coffee-bar') openDeskDrawer('sessions', 'idle');
    else if (facility === 'printer') openDeskDrawer('files');
    else if (facility === 'lounge') openDeskDrawer('harness');
  }

  function handleChipClick(kind: HudChipKind) {
    if (!office) return;
    if (kind === 'decisions' && shell.attentionStore) {
      openAttentionInbox({ tab: 'action' });
      return;
    }
    if (kind === 'failedWorkers') {
      if (shell.attentionStore) {
        openAttentionInbox({ tab: 'failures' });
        return;
      }
      const failedIds = [...office.people.values()]
        .filter(p => p.assignment?.status === 'failed')
        .map(p => p.id);
      if (failedIds.length) {
        const cursor = chipCycle.get(kind) ?? 0;
        const pick = failedIds[cursor % failedIds.length];
        chipCycle.set(kind, cursor + 1);
        open({ kind: 'person', id: pick });
      }
      return;
    }
    if (kind === 'queueDepth') {
      if (shell.attentionStore) {
        openAttentionInbox({ tab: 'queues' });
      }
      return;
    }
    if (kind === 'deliverables' || kind === 'reports') {
      openDeskDrawer('files');
      return;
    }
    if (kind === 'routine') {
      openDeskDrawer('sessions', 'idle');
      return;
    }
    let candidates: string[] = [];
    if (kind === 'decisions') {
      candidates = [...new Set(
        office.attention.decisions.map(d => d.source.conversationId).filter((id): id is string => Boolean(id)),
      )];
    } else if (kind === 'exceptions') {
      candidates = [...office.people.values()].filter(p => p.emphasis === 'exception').map(p => p.id);
    } else if (kind === 'working') {
      candidates = [...office.people.values()].filter(p => p.state === 'working').map(p => p.id);
    }
    if (!candidates.length) return;
    const cursor = chipCycle.get(kind) ?? 0;
    const pick = candidates[cursor % candidates.length];
    chipCycle.set(kind, cursor + 1);
    open({ kind: 'person', id: pick });
  }

  /** A deliverable that is a Turn opens inside the docked office chat when available, else classic view. */
  const deliverables = (options.deliverables || (openTurn => createDeliverableOpener(runtimeOpenPorts({ openTurn }))))(
    (conversationId, turn) => {
      if (canDockChat) openDockedChat(conversationId, turn);
      else shell.openConversation(conversationId, turn);
    },
  );

  /** The deliverable a desk document or trophy shows: the same item the classic sidebar lists. */
  function deliverableOf(document: DeskDocument | Office['trophies'][number]): LeadDeliverable | null {
    if ('kind' in document) {
      if (document.kind !== 'deliverable' || document.ref.source !== 'lead-report') return null;
      const teamInput = inputs.get(document.team);
      const latest = teamInput?.reports?.latest;
      const ref = document.ref;
      return reportDeliverable({
        conversationId: ref.conversationId, turnId: ref.turnId, title: document.title, createdAt: document.at,
        content: latest?.turnId === ref.turnId ? latest.content : document.title,
        ordinal: latest?.turnId === ref.turnId ? latest.ordinal : undefined,
        projectPath: teamInput?.reports?.projectPath || document.team,
      });
    }
    return mergeDeliverable({ assignmentId: document.ref.assignmentId, title: document.title, conversationId: document.ref.conversationId,
      turnId: document.ref.turnId, projectPath: inputs.get(document.team)?.reports?.projectPath || document.team, createdAt: 0 });
  }

  function open(target: OpenTarget) {
    if (disposed) return;
    if (target.kind === 'room') {
      enterRoom(target.key);
      return;
    }
    if (target.kind === 'room-exit') {
      exitRoom();
      return;
    }
    if (target.kind === 'room-incidents') {
      openRoomIncidentsDrawer(target.key);
      return;
    }
    if (target.kind === 'room-break') {
      const team = office?.teams.find(each => each.key === target.key);
      openDeskDrawer('sessions', 'projects', team?.name || '');
      return;
    }
    if (target.kind === 'facility') {
      openFacility(target.facility);
      return;
    }
    if (!office) return;
    incidentRoomKey = '';
    let personId = target.id;
    panelFocus = undefined;
    panelTeam = office.people.get(personId)?.team || '';
    if (!panelTeam) {
      const ownerTeam = office.teams.find(each => each.failedIncidents?.some(inc => inc.id === personId));
      if (ownerTeam) panelTeam = ownerTeam.key;
    }
    if (target.kind === 'document') {
      // A desk document leaves the desk once read; a trophy stays on the shelf.
      const desk = [...office.documents, ...arrived].find(each => each.id === target.id);
      const source = desk || office.trophies.find(each => each.id === target.id);
      if (!source) return;
      // Hydrate the owning team's full sources on demand (e.g. full report body
      // when seeded from the lightweight batched coordination summary).
      live.ensureTeamDetails?.(source.team);
      // A deliverable opens itself (report card, Worker result), not its author's conversation.
      const item = deliverableOf(source);
      if (item && deliverables.open(item)) {
        if (desk) opened.add(desk.id);
        schedule();
        return;
      }
      personId = source.ref.conversationId;
      panelFocus = source.ref;
      panelTeam = source.team;
      if (desk) opened.add(desk.id);
    }
    if (target.kind === 'person' && target.mode === 'chat' && canDockChat) {
      openDockedChat(personId, null);
      return;
    }
    if (disposed || !personOf(personId)) return;
    hideDrawer();
    activeConvId = personId;
    const expandTasks = target.kind === 'person' && target.mode === 'board';
    const documentId = target.kind === 'document' ? target.id : undefined;
    panelLoadError = false;
    pendingPanel = { kind: 'brief', personId, viewMode: 'brief', expandTasks, documentId, focus: true };
    if (!showBrief(personId, true, 'brief', expandTasks).found) return;
    if (panelInstance) {
      if (documentId) panelInstance.body.dataset.document = documentId;
      else delete panelInstance.body.dataset.document;
    }
    panel.setWide(dockWide);
    dock('brief');
    scene.select(personId);
    panelInstance?.focus();
    schedule();
  }

  function closePanel() {
    if (activeJournal) journals.close(activeJournal.id, activeJournal.path);
    activeJournal = undefined;
    activeConvId = '';
    incidentRoomKey = '';
    hideDrawer();
    panel.hide();
    dock('closed');
    scene.select(null);
    scene.restoreFocus();
  }

  /** A Worker whose attempt ended stays at its desk until an assignment read that reflects the ending lands
   * (its newest assignment is no longer running), or a second read after the ending, whichever comes first. */
  function trackHeld(previous: TeamInput | undefined, value: TeamInput, team: LiveTeam): Set<string> {
    const holds = held.get(team.key) || new Map<string, { at: number; reads: number }>();
    held.set(team.key, holds);
    const running = busyOf(value);
    for (const id of previous ? busyOf(previous) : []) {
      if (id !== team.leadId && !running.has(id)) holds.set(id, { at: team.assignments.at, reads: 0 });
    }
    const newest = newestAssignments(team.leadId, team.assignments.value);
    for (const [id, hold] of holds) {
      if (team.kind !== 'project') { holds.delete(id); continue; }
      if (team.assignments.at <= hold.at) continue;
      hold.at = team.assignments.at;
      hold.reads += 1;
      const row = newest.get(id);
      if (hold.reads >= 2 || !row || assignmentStatus(row) !== 'running') holds.delete(id);
    }
    return new Set(holds.keys());
  }

  function render() {
    frame = 0;
    const time = now();
    const next = new Map<string, TeamInput>();
    const titles = new Map<string, string>();
    const plans: Array<{ person: string; document: DeskDocument; leaves: boolean }> = [];
    const facts = live.state.facts;
    const busy = busyConversations(facts);
    const listed = new Set<string>();
    for (const team of live.state.teams) {
      const previous = inputs.get(team.key);
      const value = input(team, facts, busy, answered, listed);
      for (const member of team.team.value?.conversations || []) titles.set(member.conversationId, member.title);
      if (previous) {
        for (const event of reportEvents(previous, value, titles)) {
          if (event.kind === 'worker-report') {
            const document: DeskDocument = {
              id: `result:${event.assignmentId}:${event.resultRevision}`, kind: 'report', author: event.person, team: event.team,
              title: event.summary ? `${event.title} · ${event.summary}` : event.title, at: time,
              ref: { source: 'worker-result', conversationId: event.person, assignmentId: event.assignmentId,
                resultRevision: event.resultRevision, turnId: event.turnId },
            };
            if (!arrived.some(each => each.id === document.id)) arrived.push(document);
            plans.push({ person: event.person, document, leaves: !busyOf(value).has(event.person) });
          } else {
            plans.push({ person: event.person, leaves: false, document: {
              id: `report:${event.person}:${event.turnId}`, kind: event.reportKind === 'delivery' ? 'deliverable' : 'report',
              author: event.person, team: event.team, title: event.title, at: event.at,
              ref: { source: 'lead-report', conversationId: event.person, turnId: event.turnId, reportKind: event.reportKind },
            } });
          }
        }
      }
      value.held = trackHeld(previous, value, team);
      next.set(team.key, value);
    }
    inputs = next;
    for (const key of answered) if (!listed.has(key)) answered.delete(key);

    const payrollIndex = indexPayroll(live.state.payroll ?? null);
    const wageDeltas = payrollIncreases(lastPayrollIndex, payrollIndex);
    lastPayrollIndex = payrollIndex;
    const activity = live.state.activity ?? null;

    office = projectOffice(time, [...next.values()], labels, {
      payroll: payrollIndex,
      activity,
      alarmCount: alarmCount(facts),
    });
    const deniedTeams = new Set(live.state.teams.filter(team => team.reports.denied).map(team => team.key));
    const leadDocuments = new Set(office.documents.map(document => document.id));
    office.documents = [...office.documents, ...arrived.filter(document => !leadDocuments.has(document.id))]
      .filter(document => !opened.has(document.id) && !deniedTeams.has(document.team));
    // Mirror unified Attention Store items & operations onto seated office agents
    // so owner_action, live Turn gates, queue backlogs, and failed workers surface on the 2D floor.
    const attState = shell.attentionStore?.getState();
    if (attState && attState.status === 'ready') {
      for (const item of attState.snapshot.items) {
        const cid = item.source.conversationId;
        if (!cid) continue;
        const person = office.people.get(cid);
        if (!person) continue;
        if (item.tier === 'blocking_gate' || item.tier === 'decision' || item.tier === 'owner_action') {
          person.emphasis = 'decision';
        } else if (item.tier === 'exception' && !person.emphasis) {
          person.emphasis = 'exception';
        }
      }
      for (const failure of attState.operations.workerFailures) {
        const team = office.teams.find(
          each => (failure.coordinatorConversationId && each.lead.id === failure.coordinatorConversationId)
            || (failure.projectPath && each.key.replace(/[\\/]+$/, '') === failure.projectPath.replace(/[\\/]+$/, '')),
        );
        if (!team) continue;
        const list = team.failedIncidents ? [...team.failedIncidents] : [];
        const id = failure.workerConversationId || failure.assignmentId;
        if (!list.some(item => item.assignmentId === failure.assignmentId || item.id === id)) {
          list.push({
            id,
            name: failure.title,
            detail: failure.errorClass && failure.errorClass !== 'unknown' ? failure.errorClass : '',
            errorSummary: failure.errorSummary || (failure.errorClass && failure.errorClass !== 'unknown' ? failure.errorClass : ''),
            assignmentId: failure.assignmentId,
            turnId: null,
            resultRevision: null,
          });
          team.failedIncidents = list;
          team.failedWorkers = Math.max(team.failedWorkers ?? 0, list.length);
        }
      }
      for (const leadHealth of attState.operations.leads) {
        const team = office.teams.find(
          each => each.lead.id === leadHealth.conversationId
            || (leadHealth.projectPath && each.key.replace(/[\\/]+$/, '') === leadHealth.projectPath.replace(/[\\/]+$/, '')),
        );
        if (!team) continue;
        if (leadHealth.queueDepth > 0) team.queueDepth = Math.max(team.queueDepth ?? 0, leadHealth.queueDepth);
        if (leadHealth.failedWorkers > 0) team.failedWorkers = Math.max(team.failedWorkers ?? 0, leadHealth.failedWorkers);
        if (leadHealth.dirtyCheckout) team.dirtyCheckout = true;
        team.leadPhase = leadHealth.phase;
        if (leadHealth.phase === 'waiting_human_gate' || leadHealth.phase === 'blocked_owner_decision') {
          team.lead.emphasis = 'decision';
        } else if (
          leadHealth.dirtyCheckout
          || leadHealth.phase === 'queue_jammed'
          || leadHealth.phase === 'blocked_dirty_checkout'
          || leadHealth.phase === 'stalled_fault'
        ) {
          team.lead.emphasis = team.lead.emphasis || 'exception';
        }
      }
    }
    // Until every first read answers (a cold office facts baseline takes seconds), the office says so
    // rather than passing an empty or provisional floor off as the truth, and people fade in where they sit.
    const loading = !live.state.error && (live.state.loading
      || live.state.teams.some(team => sourcesOf(team).some(source => source.status === 'loading')));
    for (const plan of plans) scene.walk(plan, schedule, schedule);
    scene.update(office, loading);
    renderRoomNav();
    for (const delta of wageDeltas) scene.popWage?.(delta.conversationId, delta.deltaCny);

    const onDesk = scene.documentCounts();
    const push: PushState = !shell.push ? 'offline' : shell.push.connected() ? 'live' : 'connecting';
    let working = 0, exceptions = 0, floorFailedWorkers = 0;
    for (const person of office.people.values()) {
      if (person.state === 'working') working += 1;
      if (person.emphasis === 'exception') exceptions += 1;
      if (person.assignment?.status === 'failed') floorFailedWorkers += 1;
    }
    const attCounts = attState?.status === 'ready' ? attState.counts : null;
    const opsFailedWorkers = attState?.status === 'ready' ? attState.operations.workerFailures.length : 0;
    const teamFailedSum = office.teams.reduce((sum, team) => sum + (team.failedWorkers ?? 0), 0);
    const totalFailedWorkers = Math.max(floorFailedWorkers, opsFailedWorkers, teamFailedSum);
    const opsQueueDepth = attState?.status === 'ready'
      ? attState.operations.queueBacklogs.reduce((sum, b) => sum + b.queueDepth, 0)
      : 0;
    const teamQueueDepth = office.teams.reduce((sum, team) => sum + (team.queueDepth ?? 0), 0);
    const totalQueueDepth = Math.max(opsQueueDepth, teamQueueDepth);
    hud.update({
      push, now: time, working, routine: office.teams.reduce((sum, team) => sum + team.routine, 0),
      reports: onDesk.reports,
      decisions: Math.max(office.attention.decisions.length, attCounts?.actionRequired ?? 0),
      exceptions: Math.max(exceptions, attCounts?.exception ?? 0),
      failedWorkers: totalFailedWorkers,
      queueDepth: totalQueueDepth,
      deliverables: Math.max(onDesk.deliverables, attCounts?.deliverable ?? 0),
      loading,
      companyWageCny: office.companyWageCny,
      companyCacheSavingsCny: office.companyCacheSavingsCny,
      payrollReady: live.state.payrollStatus === 'ready',
      swarms: office.totalSwarms,
      commands: office.totalCommands,
      ddlBadge: selectWorldHudDeadlineBadge(submissionHubData, time, (key, vars) => t(key as never, vars as never)),
    });
    const activePerson = panel.person();
    if (dockMode === 'brief' && activePerson) {
      const body = panelBody();
      const priorScroll = body.scrollTop;
      const result = showBrief(activePerson, false, 'brief');
      if (result.painted && body.scrollTop !== priorScroll) body.scrollTop = priorScroll;
    } else if (dockMode === 'chat' && activePerson) {
      showBrief(activePerson, false, 'chat');
    } else if (dockMode === 'payroll' || dockMode === 'desk') {
      renderActiveDrawer(time);
    }

    stage.dataset.ready = live.state.started ? 'true' : 'false';
    stage.setAttribute('aria-busy', String(loading));
    const factsStatus = live.state.factsStatus;
    const factsActionable = factsStatus !== 'ready';
    loader.hidden = !loading && !factsActionable;
    loaderBar.hidden = !loading;
    loaderCount.hidden = !loading;
    if (factsActionable) {
      loaderTitle.dataset.officeFactsStatus = '';
      const label = factsStatus === 'loading' ? t('projectCoordination.loading')
        : factsStatus === 'cancelled' ? t('err.k.aborted.chip') : live.state.factsError || t('projectCoordination.error');
      loaderTitle.textContent = `${t('world.title')} · ${label}`;
      factsAction.textContent = t(factsStatus === 'loading' ? 'common.cancel' : 'world.brief.retry');
      if (!factsAction.isConnected) loader.append(factsAction);
    } else {
      delete loaderTitle.dataset.officeFactsStatus;
      loaderTitle.textContent = t('world.loading.title');
      if (document.activeElement === factsAction) scene.restoreFocus();
      factsAction.remove();
    }
    if (loading) {
      // One step for discovering the teams and the office facts, then every source each team reads.
      let total = 1, done = live.state.loading ? 0 : 1;
      for (const team of live.state.teams) for (const source of sourcesOf(team)) {
        if (source.status === 'idle') continue;
        total += 1;
        if (source.status !== 'loading') done += 1;
      }
      loaderBar.style.setProperty('--done', String(done / total));
      const count = t('world.loading.progress', { done, total });
      if (loaderCount.textContent !== count) loaderCount.textContent = count;
    }
    const loadFailed = live.state.error === 'load-failed';
    emptySurface.update(emptyProps(Boolean(live.state.error), loadFailed));
  }

  // The floor plan follows the stage, which spans the workspace under the HUD: a docked panel is an inset over
  // the floor (the camera pans to the chosen person) and never rearranges the office.
  const applyResize = (width: number, height: number) => {
    scene.resize(width || window.innerWidth, height || window.innerHeight);
    syncInsets();
    schedule();
  };
  const onWindowResize = () => {
    applyResize(scene.element.clientWidth, scene.element.clientHeight);
  };
  window.addEventListener('resize', onWindowResize);
  const resizeObserver = typeof ResizeObserver !== 'undefined'
    ? new ResizeObserver(entries => {
        const rect = entries.length > 0 ? entries[0]?.contentRect : undefined;
        if (rect && (rect.width <= 0 || rect.height <= 0)) return;
        applyResize(rect?.width || scene.element.clientWidth, rect?.height || scene.element.clientHeight);
      })
    : undefined;
  resizeObserver?.observe(stage);
  if (resizeObserver) {
    // ResizeObserver delivers the initial box before first paint without forcing
    // a synchronous layout immediately after root.append().
    schedule();
  } else {
    onWindowResize();
  }

  function onKey(event: KeyboardEvent) {
    if (event.key !== 'Escape') return;
    const target = event.target as HTMLElement | null;
    if (target?.closest('input, textarea, select, [contenteditable="true"]')) return;
    if (marqueeIds.length || marqueeActive) {
      marqueeIds = [];
      setMarqueeActive(false);
      scene.clearMarquee?.();
      renderMarqueeBar();
      event.preventDefault();
      return;
    }
    if (panel.isOpen() || dockMode !== 'closed') {
      closePanel();
      event.preventDefault();
      return;
    }
    if (currentViewMode().kind === 'room') {
      exitRoom();
      event.preventDefault();
    }
  }
  document.addEventListener('keydown', onKey);
  const minute = window.setInterval(() => { if (!disposed) schedule(); }, 60_000);
  void live.start();

  return {
    dispose() {
      if (disposed) return;
      disposed = true;
      window.clearInterval(minute);
      if (frame) { cancelAnimationFrame(frame); frame = 0; }
      window.removeEventListener('resize', onWindowResize);
      document.removeEventListener('keydown', onKey);
      attentionUnsub?.();
      submissionHubUnsub?.();
      submissionHubUnsub = null;
      try { resizeObserver?.disconnect(); } finally {
        try { emptySurface.dispose(); } finally {
          try { live.stop(); } finally {
            try { journals.dispose(); } finally {
              try { scene.destroy(); } finally {
                if (dockMode === 'chat') shell.setChatSuspended?.(true);
                shell.setDockWide?.(false);
                shell.dock('closed');
                panel.hide();
                hideDrawer();
                drawer?.dispose?.();
                hud.element.remove(); stage.remove(); panelHead().remove(); panelBody().remove();
                (drawer ? drawer.element : drawerPlaceholder).remove();
              }
            }
          }
        }
      }
    },
    route(_path: string) { schedule(); },
    openDockedChat(conversationId: string, turn: TurnRef | null = null) { openDockedChat(conversationId, turn); },
    openAttentionInbox(target?: AttentionFocusTarget) { openAttentionInbox(target); },
    toggleAttentionInbox() { toggleAttentionInbox(); },
    office: () => office,
    /** The scene's read-only state (who rests where, who walks, the floor plan) for specifications and audits. */
    inspect: () => scene.inspect(),
  };
}
