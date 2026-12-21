/** Conversation-first project navigation. Server binding alone confers the role.
 * The Coordinator chat shows only the Coordinator's task board (session-free:
 * no sessions, references, graphs or usage) and, on request, its task history;
 * questions are ask_human cards in the chat. Opening the visible Coordinator
 * chat reads its latest message, exactly like a messaging app. No polling.
 */
import { createButton } from '../ui';
import { t } from '../i18n';
import { apiFailure, isTransientApiFailure } from '../api/errors';
import { request as transportRequest } from '../api/transport';
import { readLiveRuntimeBinding } from '../feature-registry';
import type { CoordinatorProgressCard, CoordinatorProgressPruneResult, CoordinatorProgressView } from './coordinator-progress';
import { coordinatorProgressHeadline, coordinatorProgressText } from './coordinator-progress-summary';
import {
  buildCoordinatorOverview, coordinatorOwnerLabel, type CoordinatorOwnerIdentity, type CoordinatorOwnerKind,
} from './coordinator-progress-overview-model';
import { openCoordinatorOverview } from './coordinator-progress-overview';
import type { CoordinationSummary } from '../api/endpoint-registry/project';
import type {
  CoordinatorProgressBoard,
  CoordinatorProgressReviveRequest,
  CoordinatorProgressReviveResponse,
  CoordinatorReportState,
} from '../api/project-coordination.generated';
import { coordinationText } from './project-coordination-text';
import type { RouterWorkerModelControl } from './router-worker-model';
import type { RouterResourceCharterControl } from './router-resource-charter';
import { createCoordinatorConversationId } from './coordinator-conversation-id';
import type { ProjectCoordinationPorts } from './project-coordination';
import type { CoordinationBinding } from '../api/project-coordination.generated';
import { getSharedPageWakeCoordinator } from '../core/page-wake-coordinator';
import type { ProjectPaperShowcaseHandle } from './paper/project-paper-showcase';
import '../styles/application/33-project-coordination.css';

// Sidebar and Worker chats need only the summary, not the board view or its optional controls.
let createBoard: typeof import('./coordinator-progress').createCoordinatorProgress | undefined;
let createWorkerModel: typeof import('./router-worker-model').createRouterWorkerModel | undefined;
let createResourceCharter: typeof import('./router-resource-charter').createRouterResourceCharter | undefined;
let createPaperShowcase: typeof import('./paper/project-paper-showcase').createProjectPaperShowcase | undefined;

/** O(1) DOM/dataset fast-reject matching 01-workspace-dock.css before calling synchronous checkVisibility(). */
function isCanvasVisible(el: HTMLElement): boolean {
  if (!el.isConnected || el.hidden) return false;
  const doc = el.ownerDocument;
  const body = doc?.body;
  const ws = body?.dataset?.workspace;
  if ((ws === 'world' && body?.dataset?.conversationDock !== 'chat')
    || ws === 'devices'
    || (!ws && doc?.documentElement?.dataset?.landing === 'world')) {
    return false;
  }
  if (el.closest('[hidden], .hidden')) return false;
  return el.checkVisibility?.() !== false;
}

/** Newer board revisions of the open Coordinator chat, for a task history open over it. */
export interface CoordinatorBoardChanges { subscribe(changed: () => void): () => void }

/** One progress write as its round reports it: the board revision the Coordinator's write left. */
export interface CoordinatorProgressObservation {
  projectPath: string; conversationId: string; bindingRevision: number; revision: number;
}

/** Hub-with-satellites mark: the sidebar entry needed a recognizable identity,
 * not a bare text row that read as a stray label. */
function coordinationMark(): SVGSVGElement {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('aria-hidden', 'true'); svg.setAttribute('focusable', 'false');
  const node = (cx: string, cy: string, r: string) => {
    const circle = document.createElementNS(ns, 'circle');
    circle.setAttribute('cx', cx); circle.setAttribute('cy', cy); circle.setAttribute('r', r);
    circle.setAttribute('fill', 'currentColor'); return circle;
  };
  for (const [x, y] of [['8', '3'], ['3', '12'], ['13', '12']]) {
    const spoke = document.createElementNS(ns, 'line');
    spoke.setAttribute('x1', '8'); spoke.setAttribute('y1', '8'); spoke.setAttribute('x2', x); spoke.setAttribute('y2', y);
    spoke.setAttribute('stroke', 'currentColor'); spoke.setAttribute('stroke-width', '1');
    spoke.setAttribute('opacity', '0.45'); svg.append(spoke);
  }
  svg.append(node('8', '8', '2.6'), node('8', '3', '1.4'), node('3', '12', '1.4'), node('13', '12', '1.4'));
  return svg;
}

export function createProjectCoordinationSurface(ports: {
  sidebar: HTMLElement; canvas: HTMLElement;

  mode?: 'sidebar' | 'canvas';
  scope(): ProjectCoordinationPorts | null;
  sidebarPath(): string;
  /** Owner identity of a directory: router home, watchdog location, or a project folder. */
  owner?(path: string): { kind: CoordinatorOwnerKind; folderName?: string } | undefined;
  /** Sidebar: opens the selected folder's settings while that folder names no project directory; otherwise null. */
  folderSetup?(): (() => void) | null;
  /** Sidebar 负责人设置 of a project whose Coordinator is unbound or unavailable: opens the project workspace. */
  details(scope: ProjectCoordinationPorts): void;
  /** The board's 历史任务: opens the task history of the board shown in the canvas. */
  history(scope: ProjectCoordinationPorts, changes: CoordinatorBoardChanges): void;
  create(scope: ProjectCoordinationPorts, binding: CoordinationBinding): Promise<void> | void;

  canCreate?(): boolean;

  /** Optional live activity read for the bound coordinator conversation (streaming phase/tool). */
  liveActivity?(conversationId: string): { label: string; title?: string; streaming?: boolean } | null;

  changed?(): void;
}) {
  let alive = true, generation = 0, pending = false;
  let flight: AbortController | null = null;
  let recoveringFlight = false;
  // Failed binding demand that recovery signals retry: either shown, or kept stale behind a confirmed binding.
  let bindingFailed = false, bindingStale = false, bindingConfirmed = false;
  // The board starts folded to its one-line head: the sidebar already lists the
  // Coordinator's work, so the chat keeps its reading space until the owner opens it.
  let signature = '', projectSignature = '', boardOpen = false, finishedOpen = false;

  let rendered = '';
  let renderedBoard = '';
  let creating = false;
  /* Folder selection is local state outside the read key and the painted facts:
   * selecting the folder of a project the open conversation already showed
   * changes neither, so every refresh re-evaluates the painted Create control. */
  let createControl: { button: HTMLButtonElement; hint: HTMLElement } | undefined;
  const showCreateAvailability = (control: { button: HTMLButtonElement; hint: HTMLElement }) => {
    const allowed = ports.canCreate?.() !== false;
    control.button.disabled = creating || !allowed; control.hint.hidden = allowed;
  };
  let lastReport: CoordinatorReportState | undefined;
  // The exact report this mount acknowledged; a failed command clears it for retry.
  let acknowledgedTurnId = '';
  let unreadInView: (() => void) | null = null;
  /* The task board card and the Router's Worker model control in its footer
   * survive repaints of the same Coordinator conversation: both stay attached
   * (an open choice is never torn down by a push frame) and the control reads
   * its value once per visit. */
  let boardCard: { key: string; card: CoordinatorProgressCard; workerModel?: RouterWorkerModelControl;
    resourceCharter?: RouterResourceCharterControl; deliverables?: { destroy(): void } } | undefined;
  let paperShowcase: { path: string; handle: ProjectPaperShowcaseHandle } | undefined;
  let paperShowcaseGeneration = 0;
  let paperShowcaseLoadingPath = '';
  /* A task history open over the board re-reads when the shown board advances. */
  let shownBoardRevision = 0;
  const boardListeners = new Set<() => void>();
  const subscribeBoard = (changed: () => void) => { boardListeners.add(changed); return () => { boardListeners.delete(changed); }; };
  function dropBoardCard() {
    boardCard?.workerModel?.destroy(); boardCard?.resourceCharter?.destroy(); boardCard?.deliverables?.destroy(); boardCard?.card.el.remove();
    boardCard = undefined; shownBoardRevision = 0; renderedBoard = '';
    paperShowcaseGeneration++;
    paperShowcaseLoadingPath = '';
    paperShowcase?.handle.destroy(); paperShowcase = undefined;
  }
  function mountPaperShowcase(path: string, factory: NonNullable<typeof createPaperShowcase>) {
    paperShowcase?.handle.destroy();
    paperShowcase = {
      path,
      handle: factory({ projectPath: path, variant: 'coordinator', attachTo: ports.canvas }),
    };
    if (!paperShowcase.handle.el.hidden && paperShowcase.handle.el.parentNode !== ports.canvas) {
      ports.canvas.prepend(paperShowcase.handle.el);
    }
  }
  function ensurePaperShowcase(card: NonNullable<typeof boardCard>, path: string) {
    if (paperShowcase?.path === path) return;
    if (createPaperShowcase) {
      paperShowcaseGeneration++;
      paperShowcaseLoadingPath = '';
      mountPaperShowcase(path, createPaperShowcase);
      return;
    }
    if (paperShowcaseLoadingPath === path) return;
    paperShowcase?.handle.destroy();
    paperShowcase = undefined;
    const ticket = ++paperShowcaseGeneration;
    paperShowcaseLoadingPath = path;
    void import('./paper/project-paper-showcase').then(({ createProjectPaperShowcase }) => {
      createPaperShowcase = createProjectPaperShowcase;
      if (ticket === paperShowcaseGeneration) paperShowcaseLoadingPath = '';
      if (!alive || ticket !== paperShowcaseGeneration || boardCard !== card) return;
      mountPaperShowcase(path, createProjectPaperShowcase);
    }).catch(error => {
      if (ticket === paperShowcaseGeneration) paperShowcaseLoadingPath = '';
      console.warn('[ProjectCoordination] paper showcase unavailable', error);
    });
  }
  /* Each task of the board expands to its reports and files. The helper loads on
   * the board's first paint, off the startup path, and lives as long as the card. */
  function attachTaskDeliverables(card: NonNullable<typeof boardCard>, scope: ProjectCoordinationPorts, conversationId: string) {
    const port = scope.deliverables;
    if (!port) return;
    void import('./coordinator-task-deliverables').then(({ createTaskDeliverables }) => {
      if (boardCard !== card) return;
      const helper = createTaskDeliverables({
        conversationId, projectPath: scope.path,
        read: (query, signal) => port.read(conversationId, scope.path, query, signal),
        subscribe: port.subscribe, subscribeBoard,
      }, () => card.card.repaint());
      card.deliverables = helper;
      card.card.attachDeliverables(helper);
    }).catch(error => console.warn('[ProjectCoordination] task deliverables unavailable', error));
  }
  let unsubscribe: (() => void) | undefined;
  let subscribedPath = '';
  const norm = (path: string) => path.replace(/[/\\]+$/, '');
  /* Last resolved Coordinator per project. A folder switch can paint its row
   * from this cache before the binding read lands, so the conversation list
   * filters the same chat on the first frame and the row never pops in late. */
  const coordinatorByPath = new Map<string, string>();
  // Keep rejection handling attached even if navigation retires this demand.
  const read = <T>(request: () => Promise<T>): Promise<T> => {
    try { return request(); } catch (error) { return Promise.reject(error); }
  };
  /* Every read is a project-level fact, so one settled set remains a valid
   * first paint for any conversation of that project while fresh reads run. */
  const readProject = (scope: ProjectCoordinationPorts, binding: Promise<CoordinationBinding>, signal: AbortSignal) => {
    const progress = scope.progress ? read(() => scope.progress!.read(scope.path, signal)) : Promise.resolve(null);
    const reports = scope.reports ? read(() => scope.reports!.read(scope.path, signal)) : Promise.resolve(undefined);
    return { progress, reports, all: Promise.allSettled([binding, progress, reports]) };
  };
  type ProjectReads = Awaited<ReturnType<typeof readProject>['all']>;
  /* Newest read set of the mounted project whose binding resolved. A
   * conversation switch inside that project repaints the canvas from it at
   * once: blanking it until every fresh read landed (up to seconds) collapsed
   * the strip above the transcript, which then pushed the reading down again. */
  let settled: { path: string; reads: ProjectReads } | undefined;
  /* Binding authority for routing and navigation, independent of optional
   * report metadata. A successful binding read is enough to identify the
   * Coordinator; a later report must not delay that identity. */
  let confirmedCoordinator = '';
  /* The task board belongs to the binding, not to one chat, so arriving at the
   * Coordinator paints it at once too; paint() shows it only in that chat. */
  const resumableReads = (scope: ProjectCoordinationPorts | null): ProjectReads | undefined =>
    ports.mode !== 'sidebar' && scope && settled?.path === scope.path ? settled.reads : undefined;
  function paintSidebarPending(path: string) {
    const row = document.createElement('section');
    row.className = 'coordination-leader';
    const cached = coordinatorByPath.get(norm(path)) || '';
    row.dataset.coordinatorId = cached;
    row.setAttribute('aria-busy', 'true');
    const open = () => {
      const scope = ports.scope();
      if (!scope || norm(scope.path) !== norm(path)) return;
      scope.navigate(cached);
    };
    if (cached) {
      /* Returning to a project we already resolved opens its Coordinator at
       * once; only the binding refresh is still pending. A loading row that
       * withheld its click target read as a dead "正在加载" entry. */
      row.tabIndex = 0; row.setAttribute('role', 'button');
      row.title = t('projectCoordination.openCoordinator');
      row.addEventListener('click', open);
      row.addEventListener('keydown', event => {
        if (event.target !== row) return;
        if (event.key !== 'Enter' && event.key !== ' ') return;
        event.preventDefault(); open();
      });
    }
    const mark = document.createElement('span'); mark.className = 'coordination-leader-mark';
    mark.setAttribute('aria-hidden', 'true'); mark.append(coordinationMark());
    const body = document.createElement('span'); body.className = 'coordination-leader-body';
    const label = document.createElement('span'); label.className = 'coordination-leader-label';
    label.textContent = t('projectCoordination.coordinator'); body.append(label);
    const meta = document.createElement('span'); meta.className = 'coordination-leader-meta';
    meta.textContent = t('common.loading'); body.append(meta);
    row.append(mark, body);
    if (cached) {
      const go = document.createElement('span'); go.className = 'coordination-leader-go';
      go.setAttribute('aria-hidden', 'true'); go.textContent = '›'; row.append(go);
    }
    ports.sidebar.replaceChildren(row);
  }
  /** The folder has no project to bind yet: its row says so and opens the settings where a directory is added. */
  function paintSidebarSetup() {
    const row = document.createElement('section');
    row.className = 'coordination-leader';
    row.dataset.coordinatorId = '';
    const mark = document.createElement('span'); mark.className = 'coordination-leader-mark';
    mark.setAttribute('aria-hidden', 'true'); mark.append(coordinationMark());
    const body = document.createElement('span'); body.className = 'coordination-leader-body';
    const label = document.createElement('span'); label.className = 'coordination-leader-label';
    label.textContent = t('projectCoordination.coordinator');
    const meta = document.createElement('span'); meta.className = 'coordination-leader-meta';
    meta.textContent = t('projectCoordination.noDirectory');
    body.append(label, meta);
    const actions = document.createElement('span'); actions.className = 'coordination-leader-actions';
    // Resolved on click: switching between two such folders keeps this row but changes its folder.
    actions.append(createButton({ label: t('folder.settings.title'), size: 'sm', onClick: () => ports.folderSetup?.()?.() }));
    row.append(mark, body, actions);
    ports.sidebar.replaceChildren(row);
  }
  function invalidate(reason?: 'reconnect' | 'frame') {
    if (reason === 'frame' && flight) {
      // A snapshot read before a project frame cannot answer that frame,
      // even if an uncooperative transport ignores abort.
      generation++; flight.abort(); flight = null; pending = false; recoveringFlight = false;
    } else if (reason === 'reconnect') {
      if (flight && !recoveringFlight) {
        // A transport left behind by a restart may never answer. Fence it before
        // starting the one recovery read; duplicate reconnects join that read.
        generation++; flight.abort(); flight = null; pending = false; recoveringFlight = true;
      } else if (!flight) recoveringFlight = true;
    }
    pending = true; void refresh(true);
  }
  /* Recovery signals retry failed demand, never ordinary list renders or a timer
   * of this surface. Besides its own browser events, the application's shared
   * revalidation (push reconnect, backend recovery, its reconcile) calls
   * recover(). A read already in flight is that retry, so one signal heard on
   * both paths reads once. */
  function recover(): boolean {
    if (!alive || document.visibilityState === 'hidden' || !(bindingFailed || bindingStale)) return false;
    if (!flight) invalidate();
    return true;
  }
  function recoverBinding() {
    if (document.visibilityState !== 'hidden' && !recover()) unreadInView?.();
  }
  const stopWake = getSharedPageWakeCoordinator().onWake(recoverBinding, { immediate: true });
  // Painted facts carry no language, so a switch repaints the row and the board in the new one.
  const repaintLanguage = () => { rendered = ''; renderedBoard = ''; void refresh(true); };
  window.addEventListener('tofu:language-change', repaintLanguage);
  async function refresh(force = false) {
    if (!alive) return;
    if (createControl && ports.sidebar.contains(createControl.button)) showCreateAvailability(createControl);
    const scope = ports.scope();
    const setup = ports.mode === 'sidebar' && !scope ? ports.folderSetup?.() ?? null : null;
    const key = JSON.stringify([scope?.path, scope?.currentConversationId, ports.sidebarPath(), !!scope?.workerModel, !!setup]);

    if (!force && key === signature) return;
    let resumed: ProjectReads | undefined;
    if (key !== signature) {
      /* Only a project/folder switch (or unmount) tears the surfaces down; a
       * conversation switch inside one project must leave the coordinator row
       * mounted so the sidebar does not jump. */
      const projectKey = JSON.stringify([scope?.path, ports.sidebarPath(), !!setup]);
      const projectChanged = projectKey !== projectSignature;
      projectSignature = projectKey;
      signature = key; generation++;
      flight?.abort(); flight = null; pending = false; recoveringFlight = false;
      dropBoardCard();
      if (projectChanged) {
        bindingFailed = false; bindingStale = false; bindingConfirmed = false;
        /* Paint the row shell synchronously on a folder switch. Clearing the
         * container here left the sidebar empty until the binding read
         * resolved, then the row pushed the conversation list down. */
        if (ports.mode !== 'canvas' && scope && norm(ports.sidebarPath()) === norm(scope.path)) paintSidebarPending(scope.path);
        else if (setup) paintSidebarSetup();
        else ports.sidebar.replaceChildren();
        ports.canvas.replaceChildren(); finishedOpen = false; rendered = ''; renderedBoard = '';
        lastReport = undefined; acknowledgedTurnId = ''; settled = undefined; confirmedCoordinator = '';
      } else {
        // The previous conversation's canvas must not remain while the new
        // scope reads are in flight: it is repainted from the settled project
        // reads below, or cleared. Sidebar geometry stays stable.
        resumed = resumableReads(scope);
        if (!resumed) ports.canvas.replaceChildren();
      }
      unreadInView = null;
    }
    if (!scope) { unsubscribe?.(); unsubscribe = undefined; subscribedPath = ''; return; }
    if (subscribedPath !== scope.path) {
      unsubscribe?.(); subscribedPath = scope.path;
      unsubscribe = scope.subscribe?.(invalidate);
    }
    if (flight) { pending = true; return; }
    const controller = new AbortController();
    flight = controller; pending = false;
    if (boardCard?.card.invalidateEvidence()) { rendered = ''; renderedBoard = ''; }
    const own = generation;
    const valid = () => alive && own === generation && norm(scope.currentPath()) === norm(scope.path)
      && (ports.mode === 'sidebar' || !scope.currentConversation || scope.currentConversation() === scope.currentConversationId);
    const bindingRequest = read(() => scope.binding(scope.path, controller.signal));
    void bindingRequest.then(binding => {
      if (!valid()) return;
      confirmedCoordinator = binding.availability === 'available' ? binding.conversationId : '';
    }, () => { /* a rejected binding is handled by paint and keep/stale policy */ });
    const projectReads = readProject(scope, bindingRequest, controller.signal);
    const allReads = projectReads.all;
    let reportSettled = false;
    void projectReads.reports.then(() => { reportSettled = true; }, () => { reportSettled = true; });
    /* Owner names and the all-coordinators overview come from one owner-wide
     * summary joined through the presence epoch cache. A slow or failed summary
     * never holds the board's first paint: the board paints with role/folder
     * fallbacks and repaints when the summary settles. */
    let ownerSummary: CoordinationSummary | undefined;
    const ownerSummaryRead = scope.summary
      ? read(() => scope.summary!(controller.signal)).catch(() => undefined)
      : null;
    if (ownerSummaryRead) {
      void ownerSummaryRead.then(value => {
        if (!valid()) return;
        ownerSummary = value && typeof value === 'object' ? value : undefined;
        void allReads.then(results => { if (valid() && own === generation) void paint(results); });
      });
    }
    /* `resumed` repaints from settled reads inside a conversation switch; the
     * conversation list it would refresh has not changed. */
    const paint = async (results: ProjectReads, detailsPending = false, resumed = false, reportPending = false) => {
      const [bindingRead, progressRead, reportRead] = results;
      if (!valid()) return;
      const ownerInfo = ports.owner?.(scope.path);
      const ownerIdentity: CoordinatorOwnerIdentity = {
        kind: ownerInfo?.kind ?? 'project', projectPath: scope.path, folderName: ownerInfo?.folderName,
      };
      const ownerLabel = coordinatorOwnerLabel(ownerIdentity, ownerSummary);
      const overview = buildCoordinatorOverview(ownerSummary, path =>
        (norm(path) === norm(scope.path) ? ownerIdentity.folderName : ports.owner?.(path)?.folderName));
      if (bindingRead.status === 'rejected' && (ports.canvas.childElementCount || ports.mode === 'sidebar' && ports.sidebar.childElementCount)) {
        const failure = apiFailure(bindingRead.reason);
        console.warn(`[ProjectCoordination] Binding read failed: code=${failure.code ?? 'unknown'} status=${failure.status} requestId=${failure.requestId ?? 'unknown'}`);
        /* A read the server never answered, or asked to repeat, is no evidence
         * against the binding this mount already painted from a successful read:
         * keep it usable and unflagged until a recovery or project signal re-reads. */
        if (bindingConfirmed && !bindingFailed && isTransientApiFailure(bindingRead.reason)) {
          if (boardCard?.card.invalidateEvidence()) { rendered = ''; renderedBoard = ''; }
          bindingStale = true; return;
        }
        bindingFailed = true;
        const denial = failure.status === 401 || failure.status === 403;
        const deniedFocus = denial && (ports.sidebar.contains(document.activeElement) || ports.canvas.contains(document.activeElement));
        if (denial) {
          // A denial is evidence against continued visibility, not an offline
          // retry: remove the old board and cached navigation authority.
          coordinatorByPath.delete(norm(scope.path)); settled = undefined; lastReport = undefined;
          confirmedCoordinator = ''; bindingConfirmed = false; unreadInView = null; dropBoardCard(); ports.canvas.replaceChildren();
          if (ports.mode !== 'canvas' && norm(ports.sidebarPath()) === norm(scope.path)) {
            paintSidebarPending(scope.path);
          }
        }
        const pendingRow = ports.mode !== 'canvas'
          ? ports.sidebar.querySelector<HTMLElement>('.coordination-leader[aria-busy="true"]') : null;
        if (pendingRow) {
          // Cloning also removes cached click/key handlers: an unavailable
          // binding cannot retain a navigation target behind an error label.
          const safeRow = pendingRow.cloneNode(true) as HTMLElement;
          safeRow.removeAttribute('aria-busy'); safeRow.removeAttribute('role'); safeRow.removeAttribute('tabindex');
          safeRow.dataset.coordinatorId = '';
          safeRow.querySelector('.coordination-leader-go')?.remove();
          const meta = safeRow.querySelector('.coordination-leader-meta');
          if (meta) meta.textContent = t('projectCoordination.error');
          pendingRow.replaceWith(safeRow);
          coordinatorByPath.delete(norm(scope.path));
          /* The cached identity no longer applies, so the list must stop hiding
           * the conversation it claimed. The re-render's own refresh returns at
           * the unchanged signature; it does not queue another read. */
          ports.changed?.();
        }
        const host = ports.mode === 'sidebar' ? ports.sidebar : ports.canvas;
        host.querySelector('.coordination-read-error')?.remove();
        const warning = document.createElement('div'); warning.className = 'coordination-read-error'; warning.dataset.kind = 'binding'; warning.setAttribute('role', 'status');
        const cause = failure.code === 'timeout' ? t('err.k.timeout.chip')
          : failure.code === 'network' ? t('err.k.network.chip') : failure.message;
        const retry = createButton({ label: t('projectCoordination.retry'), size: 'sm', variant: 'ghost', onClick: () => invalidate() });
        warning.append(coordinationText(`${t('projectCoordination.error')} · ${cause}`, 'small'), retry);
        host.append(warning);
        if (deniedFocus) retry.focus({ preventScroll: true });
        return;
      }
      bindingFailed = bindingRead.status === 'rejected'; bindingStale = false;
      // Recovery clears binding errors immediately. A report warning stays
      // until report evidence changes, including on an identical repaint.
      ports.canvas.querySelector('.coordination-read-error[data-kind="binding"]')?.remove();
      ports.sidebar.querySelector('.coordination-read-error[data-kind="binding"]')?.remove();
      const binding: CoordinationBinding | null = bindingRead.status === 'fulfilled' ? bindingRead.value : null;
      // A Coordinator without a progress port (the Router Watchdog) has no board to show.
      const coordinatorChat = ports.mode !== 'sidebar' && binding?.availability === 'available'
        && binding.conversationId === scope.currentConversationId ? binding.conversationId : '';
      if (coordinatorChat && scope.progress) {
        const needBoard = !createBoard;
        const needWorkerModel = !createWorkerModel;
        const needResourceCharter = !createResourceCharter;
        if (needBoard || needWorkerModel || needResourceCharter) {
          const [boardMod, workerMod, charterMod] = await Promise.all([
            needBoard ? import('./coordinator-progress').catch(error => {
              console.warn('[ProjectCoordination] board view unavailable', error);
              return undefined;
            }) : undefined,
            needWorkerModel ? import('./router-worker-model').catch(error => {
              console.warn('[ProjectCoordination] worker model control unavailable', error);
              return undefined;
            }) : undefined,
            needResourceCharter ? import('./router-resource-charter').catch(error => {
              console.warn('[ProjectCoordination] resource charter control unavailable', error);
              return undefined;
            }) : undefined,
          ]);
          if (boardMod) createBoard = boardMod.createCoordinatorProgress;
          if (workerMod) createWorkerModel = workerMod.createRouterWorkerModel;
          if (charterMod) createResourceCharter = charterMod.createRouterResourceCharter;
          if (!valid()) return;
        }
      }
      const boardViewUnavailable = !!(coordinatorChat && scope.progress && !createBoard);
      const progress = progressRead.status === 'fulfilled' ? progressRead.value : null;
      // A board belongs to the exact project and binding, never merely a
      // conversation ID that another project or older binding can share.
      const progressMatches = !progress || !!binding && typeof progress.projectPath === 'string'
        && norm(progress.projectPath) === norm(scope.path)
        && progress.conversationId === binding.conversationId && progress.bindingRevision === binding.revision;
      const progressUnavailable = progressRead.status === 'rejected' || !progressMatches;
      const progressBoard: CoordinatorProgressBoard | null = progress && progressMatches ? progress.board : null;
      const translation = progressBoard ? progress?.translation : undefined;
      const workEvidence = progressBoard && !detailsPending && !resumed ? progress?.workEvidence : undefined;
      const progressEvidence = progressBoard && !detailsPending && !resumed ? progress?.progressEvidence : undefined;
      const progressOpenQuestions = progressBoard && !detailsPending && !resumed ? progress?.openQuestions : undefined;
      const progressWaitDiagnostics = progressBoard && !detailsPending && !resumed ? progress?.waitDiagnostics : undefined;
      const progressStalledTaskKeys = progressBoard && !detailsPending && !resumed ? progress?.stalledTaskKeys : undefined;
      const progressOrphanedTaskKeys = progressBoard && !detailsPending && !resumed ? progress?.orphanedTaskKeys : undefined;
      const progressUnverifiedTaskKeys = progressBoard && !detailsPending && !resumed ? progress?.unverifiedTaskKeys : undefined;
      const progressKeyBuckets = progressStalledTaskKeys !== undefined || progressOrphanedTaskKeys !== undefined
        || progressUnverifiedTaskKeys !== undefined
        ? { stalledTaskKeys: progressStalledTaskKeys, orphanedTaskKeys: progressOrphanedTaskKeys,
            unverifiedTaskKeys: progressUnverifiedTaskKeys }
        : undefined;

      const returnedReport = reportRead.status === 'fulfilled' ? reportRead.value : undefined;
      const reportMatches = !returnedReport || !!binding && typeof returnedReport.projectPath === 'string'
        && norm(returnedReport.projectPath) === norm(scope.path)
        && returnedReport.conversationId === binding.conversationId && returnedReport.bindingRevision === binding.revision;
      const reportFailure = !detailsPending && !reportPending
        ? reportRead.status === 'rejected' ? apiFailure(reportRead.reason)
          : !reportMatches ? apiFailure(new Error(t('projectCoordination.unavailable'))) : null : null;
      if (!reportMatches || reportFailure && (reportFailure.status === 401 || reportFailure.status === 403)) lastReport = undefined;
      if (!detailsPending && !reportPending && reportRead.status === 'fulfilled' && reportMatches) lastReport = returnedReport;
      const report = lastReport && typeof lastReport.projectPath === 'string' && norm(lastReport.projectPath) === norm(scope.path)
        && lastReport.conversationId === binding?.conversationId
        && lastReport.bindingRevision === binding?.revision ? lastReport : undefined;
      // A settled non-unread report changes no visible fact, so it must not
      // replace the row or its focus. Unread state and failures do.
      const visibleReport = report?.unread ? report : null;
      const live = binding?.availability === 'available'
        ? ports.liveActivity?.(binding.conversationId) ?? null
        : null;
      const facts = JSON.stringify([key, detailsPending, binding, progressBoard, translation, workEvidence, progressEvidence, progressOpenQuestions, progressWaitDiagnostics, progressStalledTaskKeys, progressOrphanedTaskKeys, progressUnverifiedTaskKeys, progressUnavailable, boardViewUnavailable, visibleReport, live, ownerLabel, overview,
        reportFailure && [reportFailure.code, reportFailure.status, reportFailure.message]]);
      if (facts === rendered) return;
      rendered = facts;
      bindingConfirmed = bindingRead.status === 'fulfilled';

      const boardScroll = boardOpen && boardCard && ports.mode !== 'sidebar' && boardCard.card.el.isConnected
        ? ports.canvas.querySelector('.coordinator-progress-body')?.scrollTop ?? 0 : 0;
      const focused = document.activeElement;
      const focusHost = focused && ports.sidebar.contains(focused) ? ports.sidebar
        : focused && ports.canvas.contains(focused) ? ports.canvas : null;
      const focusLabel = focusHost ? focused?.textContent : null;

      const focusKey = focusHost && focused instanceof HTMLElement ? focused.dataset.coordinationFocus : undefined;
      const focusLeader = focused instanceof HTMLElement && focused.matches('.coordination-leader[role="button"]');
      const details = () => { if (valid()) ports.details(scope); };
      const history = () => { if (valid()) ports.history(scope, { subscribe: subscribeBoard }); };
      const navigate = (id: string) => {
        const sidebarCurrent = ports.mode === 'sidebar' && alive && norm(ports.sidebarPath()) === norm(scope.path);
        if (sidebarCurrent || valid()) scope.navigate(id);
      };

      if (coordinatorChat && scope.progress && createBoard) {
        const boardKey = JSON.stringify([scope.path, coordinatorChat]);
        if (boardCard?.key !== boardKey) {
          dropBoardCard();
          // The Worker model sits in the board's footer beside Manage work, not on a line of its own.
          const workerModel = scope.workerModel && createWorkerModel ? createWorkerModel(scope.workerModel, scope.path) : undefined;
          const resourceCharter = scope.resourceCharter && createResourceCharter ? createResourceCharter(scope.path, scope.resourceCharter) : undefined;
          const footerNodes = [workerModel?.el, resourceCharter?.el].filter((node): node is HTMLDivElement => !!node);
          boardCard = { key: boardKey, workerModel, resourceCharter, card: createBoard({
            open: boardOpen, finishedOpen,
            footer: footerNodes.length === 1 ? footerNodes[0] : footerNodes.length > 1 ? footerNodes : undefined,
            toggle: open => { boardOpen = open; }, toggleFinished: open => { finishedOpen = open; },
          }) };
          attachTaskDeliverables(boardCard, scope, coordinatorChat);
        }
      } else dropBoardCard();
      ports.sidebar.replaceChildren();
      for (const child of [...ports.canvas.childNodes]) {
        if (child !== boardCard?.card.el && child !== paperShowcase?.handle.el) child.remove();
      }
      if (ports.mode !== 'canvas' && norm(ports.sidebarPath()) === norm(scope.path)) {
        const available = binding?.availability === 'available';
        if (available) coordinatorByPath.set(norm(scope.path), binding!.conversationId);
        else coordinatorByPath.delete(norm(scope.path));
        const row = document.createElement('section'); row.className = 'coordination-leader';
        row.dataset.coordinatorId = available ? binding!.conversationId : '';
        if (available) {
          row.tabIndex = 0; row.setAttribute('role', 'button');
          row.title = t('projectCoordination.openCoordinator');
          const open = () => navigate(binding!.conversationId);
          row.addEventListener('click', open);
          row.addEventListener('keydown', event => {
            if (event.target !== row) return;
            if (event.key !== 'Enter' && event.key !== ' ') return;
            event.preventDefault(); open();
          });
          if (binding!.conversationId === scope.currentConversationId) row.setAttribute('aria-current', 'page');
        }
        // The mark and the work tally explain what this fixed row is; a bare
        // name read as a stray label above the date groups.
        const mark = document.createElement('span'); mark.className = 'coordination-leader-mark';
        mark.setAttribute('aria-hidden', 'true'); mark.append(coordinationMark());
        const body = document.createElement('span'); body.className = 'coordination-leader-body';
        const leader = document.createElement('span'); leader.className = 'coordination-leader-label';
        leader.textContent = ownerLabel || t('projectCoordination.coordinator'); body.append(leader);
        const meta = document.createElement('span'); meta.className = 'coordination-leader-meta';
        if (available) {
          const baseMeta = detailsPending ? t('common.loading')
            : progressUnavailable ? t('projectCoordination.boardUnavailable')
            : coordinatorProgressHeadline(progressBoard, progressEvidence, progress?.taskKeys, 'sidebar', progressKeyBuckets)
              ?? t('projectCoordination.sidebarIdle');
          meta.textContent = live?.label
            ? (progressBoard ? `${baseMeta} · ${live.label}` : live.label)
            : baseMeta;
          if (live?.streaming) row.dataset.liveBusy = 'true';
          const titleParts = [t('projectCoordination.openCoordinator')];
          if (progressBoard) titleParts.push(coordinatorProgressText(translation, progressBoard.summary));
          if (live?.title || live?.label) titleParts.push(live.title || live.label);
          row.title = titleParts.join(' · ');
        } else {
          meta.textContent = t(!binding ? 'projectCoordination.error' : binding.availability === 'unbound'
            ? 'projectCoordination.unbound' : 'projectCoordination.unavailable');
        }
        if (available && report?.unread && report.latest) {
          // The title as the conversation shows it: its display translation when it has one.
          const reportTitle = report.latest.translatedTitle ?? report.latest.title;
          meta.textContent = reportTitle;
          const badge = document.createElement('span'); badge.className = 'coordination-leader-unread';
          badge.textContent = '•';
          badge.setAttribute('aria-label', t('projectCoordination.report.unread'));
          leader.append(badge); row.dataset.unread = 'true';
          row.title = `${t('projectCoordination.report.unread')} · ${reportTitle}`;
        }
        body.append(meta); row.append(mark, body);
        if (available) {
          row.append(createCoordinatorConversationId(() => binding!.conversationId));
          const go = document.createElement('span'); go.className = 'coordination-leader-go';
          go.setAttribute('aria-hidden', 'true'); go.textContent = '›'; row.append(go);
        } else {
          const actions = document.createElement('span'); actions.className = 'coordination-leader-actions';
          if (binding?.availability === 'unbound') {
            const create = createButton({ label: t('projectCoordination.create'), size: 'sm', onClick: async () => {
              if (!valid() || creating || ports.canCreate?.() === false) return;
              creating = true; create.disabled = true;
              const feedback = document.createElement('p'); feedback.setAttribute('role', 'alert');
              actions.querySelector('[role="alert"]')?.remove();
              try { await ports.create(scope, binding); }
              catch (error) {
                if (valid()) { feedback.textContent = error instanceof Error ? error.message : String(error); actions.append(feedback); }
                return;
              } finally { creating = false; showCreateAvailability(control); }
              if (valid()) await refresh(true);
            } });
            const control = { button: create, hint: coordinationText(t('projectCoordination.selectFolder'), 'small') };
            showCreateAvailability(control); createControl = control;
            actions.append(create, control.hint);
          }
          actions.append(createButton({ label: t('projectCoordination.setup'), size: 'sm', variant: 'ghost', onClick: details }));
          row.append(actions);
        }
        ports.sidebar.append(row);
        if (reportFailure) {
          const warning = document.createElement('div'); warning.className = 'coordination-read-error'; warning.dataset.kind = 'report';
          warning.setAttribute('role', 'status');
          const cause = reportFailure.code === 'timeout' ? t('err.k.timeout.chip')
            : reportFailure.code === 'network' ? t('err.k.network.chip') : reportFailure.message;
          warning.append(coordinationText(`${t('projectCoordination.error')} · ${cause}`, 'small'),
            createButton({ label: t('projectCoordination.retry'), size: 'sm', variant: 'ghost', onClick: () => invalidate() }));
          ports.sidebar.append(warning);
        }
      }
      // The sidebar owns navigation only, never the active conversation canvas.
      if (ports.mode !== 'sidebar' && binding?.availability === 'available' && binding.conversationId === scope.currentConversationId) {
        if (boardCard) {
          const boardSig = JSON.stringify([boardCard.key, progressUnavailable, progressBoard, translation, progress?.taskKeys, workEvidence, progressEvidence, progressOpenQuestions, progressWaitDiagnostics, progressStalledTaskKeys, progressOrphanedTaskKeys, progressUnverifiedTaskKeys, ownerLabel, overview]);
          if (boardSig !== renderedBoard) {
            renderedBoard = boardSig;
            const view: CoordinatorProgressView = progressUnavailable ? { kind: 'unavailable', ownerLabel }
              : progressBoard ? {
                  kind: 'board', board: progressBoard, translation, taskKeys: progress?.taskKeys,
                  workEvidence, progressEvidence, openQuestions: progressOpenQuestions,
                  waitDiagnostics: progressWaitDiagnostics,
                  stalledTaskKeys: progressStalledTaskKeys, orphanedTaskKeys: progressOrphanedTaskKeys,
                  unverifiedTaskKeys: progressUnverifiedTaskKeys, projectPath: scope.path, ownerLabel,
                }
                : { kind: 'empty', ownerLabel };
            const prune = async (
              opts?: { includeLimits?: boolean; onlyLimits?: boolean; onlyCancelled?: boolean },
            ): Promise<CoordinatorProgressPruneResult> => {
              const payload = opts?.onlyCancelled
                ? { path: scope.path, prune_cancelled: true }
                : opts?.onlyLimits
                  ? {
                      path: scope.path,
                      prune_completed: false,
                      prune_cancelled: false,
                      prune_limits: true,
                      prune_orphaned_dispatches: false,
                    }
                  : {
                      path: scope.path,
                      prune_completed: true,
                      prune_cancelled: true,
                      ...(opts?.includeLimits ? { prune_limits: true } : {}),
                      prune_orphaned_dispatches: true,
                    };
              const result = scope.progress?.prune
                ? await scope.progress.prune(payload)
                : await transportRequest<CoordinatorProgressPruneResult>(
                  '/api/v4/project/coordination/progress/prune',
                  { method: 'POST', json: payload, onError: 'throw' },
                );
              invalidate();
              return result;
            };
            const revive = async (
              req: Omit<CoordinatorProgressReviveRequest, 'path'>,
            ): Promise<CoordinatorProgressReviveResponse> => {
              const payload: CoordinatorProgressReviveRequest = { path: scope.path, ...req };
              const result = scope.progress?.revive
                ? await scope.progress.revive(payload)
                : await transportRequest<CoordinatorProgressReviveResponse>(
                  '/api/v4/project/coordination/progress/revive',
                  { method: 'POST', json: payload, onError: 'throw' },
                );
              invalidate();
              return result;
            };
            const openQuestion = (question: { conversationId: string; turnId: string; ordinal?: number; guidanceId: string }) => {
              type OpenAtQuestion = (conversationId: string, question: { turnId: string; ordinal?: number; guidanceId: string }) => void;
              const openAt = readLiveRuntimeBinding('openConversationAtQuestion') as OpenAtQuestion | undefined;
              if (openAt) {
                openAt(question.conversationId, {
                  turnId: question.turnId,
                  ...(question.ordinal !== undefined ? { ordinal: question.ordinal } : {}),
                  guidanceId: question.guidanceId,
                });
              } else {
                navigate(question.conversationId);
              }
            };
            const openOverview = () => {
              void openCoordinatorOverview({ model: overview, openConversation: navigate }).catch(error => {
                console.warn('[ProjectCoordination] coordinator overview unavailable', error);
              });
            };
            const openAttentionItem = (target: { taskKey?: string; guidanceId?: string; conversationId?: string }) => {
              const openCenter = readLiveRuntimeBinding('openAttentionCenter') as
                | ((focus?: { taskKey?: string; guidanceId?: string; conversationId?: string }) => void)
                | undefined;
              if (typeof openCenter === 'function') {
                openCenter({
                  ...target,
                  conversationId: target.conversationId || binding.conversationId,
                });
              } else if (target.guidanceId) {
                const matched = progressOpenQuestions?.find(q => q.guidanceId.trim() === target.guidanceId?.trim());
                if (matched) openQuestion(matched);
              }
            };
            boardCard.card.render(view, {
              history, retry: invalidate, openWorker: navigate, prune, revive, openQuestion, openAttentionItem, openOverview,
            });
          }
          if (progressBoard && progressBoard.revision !== shownBoardRevision) {
            const first = shownBoardRevision === 0;
            shownBoardRevision = progressBoard.revision;
            if (!first) for (const changed of [...boardListeners]) changed();
          }
          if (scope.path && paperShowcase?.path !== scope.path) {
            ensurePaperShowcase(boardCard, scope.path);
          }
          if (paperShowcase && !paperShowcase.handle.el.hidden && paperShowcase.handle.el.parentNode !== ports.canvas) {
            ports.canvas.prepend(paperShowcase.handle.el);
          }
          if (boardCard.card.el.parentNode !== ports.canvas) ports.canvas.append(boardCard.card.el);
          if (boardOpen && boardScroll > 0) {
            const body = ports.canvas.querySelector('.coordinator-progress-body');
            if (body) body.scrollTop = boardScroll;
          }
        } else if (boardViewUnavailable) {
          const warning = document.createElement('div'); warning.className = 'coordination-read-error';
          warning.setAttribute('role', 'status');
          warning.append(coordinationText(t('coordinatorProgress.unavailable'), 'small'),
            createButton({ label: t('projectCoordination.retry'), size: 'sm', variant: 'ghost', onClick: () => invalidate() }));
          ports.canvas.append(warning);
        }
        const latest = report?.unread ? report.latest : null;
        if (latest && scope.reports) {
          // The open, visible Coordinator chat shows its latest message, so it
          // is read. The exact Turn ID keeps a stale view from reading a newer one.
          // Visible means rendered too: a workspace can keep the chat column
          // mounted but hidden (the office world), and an unseen report stays unread.
          const acknowledge = () => {
            if (!valid() || document.visibilityState === 'hidden' || acknowledgedTurnId === latest.turnId) return;
            if (!isCanvasVisible(ports.canvas)) return;
            acknowledgedTurnId = latest.turnId; unreadInView = null;
            scope.reports!.markRead({ path: scope.path, conversationId: binding.conversationId,
              bindingRevision: binding.revision, turnId: latest.turnId })
              .then(state => { if (valid() && state) { lastReport = state; invalidate(); } })
              .catch(() => {
                // The next visibility/online signal retries; the message stays unread.
                if (acknowledgedTurnId === latest.turnId) { acknowledgedTurnId = ''; unreadInView = acknowledge; }
              });
          };
          unreadInView = acknowledge;
          acknowledge();
        }
      } else {
        // A Worker chat the Coordinator created keeps one way back to it.
        const related = scope.conversations?.().some(item => item.id === scope.currentConversationId
          && item.coordinatorId === binding?.conversationId);
        if (related && binding?.availability === 'available') ports.canvas.append(createButton({
          label: t('projectCoordination.returnCoordinator'), size: 'sm', variant: 'ghost', onClick: () => navigate(binding.conversationId),
        }));
      }
      if (!binding && ports.mode !== 'canvas') ports.sidebar.append(createButton({ label: t('projectCoordination.retry'), size: 'sm', onClick: () => invalidate() }));

      if (focusHost) {
        const replacement = focusLeader ? focusHost.querySelector<HTMLElement>('.coordination-leader[role="button"]')
          : [...focusHost.querySelectorAll<HTMLElement>('button, summary, [data-coordination-focus]')]
            .find(node => focusKey ? node.dataset.coordinationFocus === focusKey : node.textContent === focusLabel);
        replacement?.focus({ preventScroll: true });
      }
      if (!resumed) ports.changed?.();
    };
    // A denied report must not remain visible behind a slower progress read.
    // Repaint from the last authorized binding/board as soon as both are known.
    void projectReads.reports.catch(error => {
      const failure = apiFailure(error);
      if (failure.status !== 401 && failure.status !== 403) return;
      void bindingRequest.then(binding => {
        const last = settled;
        if (!valid() || last?.path !== scope.path || last.reads[0].status !== 'fulfilled'
          || last.reads[0].value.conversationId !== binding.conversationId
          || last.reads[0].value.revision !== binding.revision) return;
        void paint([last.reads[0], last.reads[1], { status: 'rejected', reason: error }], false, false, false);
      }, () => undefined);
    });
    try {
      // A resumed canvas paints synchronously once its board view has been loaded.
      if (resumed) await paint(resumed, false, true);
      if (ports.mode === 'sidebar') {
        // Binding establishes navigation authority. Optional work/report reads
        // enrich the row later and must never hold its click target hostage.
        const [bindingRead] = await Promise.allSettled([bindingRequest]);
        const row = ports.sidebar.querySelector<HTMLElement>('.coordination-leader');
        const needsBindingPaint = !row || row.hasAttribute('aria-busy') || bindingFailed || bindingRead.status === 'rejected'
          || row.dataset.coordinatorId !== (bindingRead.value.availability === 'available' ? bindingRead.value.conversationId : '');
        if (needsBindingPaint) await paint([
          bindingRead,
          { status: 'fulfilled', value: null },
          { status: 'fulfilled', value: undefined },
        ], true);
        if (!valid() || bindingRead.status === 'rejected') { controller.abort(); return; }
        // The work headline is independent of unread-report metadata. A slow
        // report must not leave a completed board looking like a loading row.
        const [progressRead] = await Promise.allSettled([projectReads.progress]);
        if (!valid()) return;
        if (!reportSettled) await paint([
          bindingRead, progressRead, { status: 'fulfilled', value: undefined },
        ], false, false, true);
      }
      const reads = await allReads;
      if (own === generation && reads[0].status === 'fulfilled') settled = { path: scope.path, reads };
      await paint(reads);
    } finally {
      if (flight === controller) {
        flight = null; recoveringFlight = false;
        if (alive && pending) void refresh(true);
        else if (alive && !valid()) void refresh();
      }
    }
  }
  /** The shown project's bound Coordinator from its newest settled binding read ('' when none). */
  const coordinatorId = () => confirmedCoordinator;
  /* Newest board revision a progress round asked this surface to read, per binding. */
  let observed = { binding: '', revision: 0 };
  /** A progress round of the bound Coordinator reached the open conversation. Its
   * stream carries writes from every process, while a project push reaches only
   * the writer's own sockets (the execution host has none), so a newer board
   * revision than the one shown re-reads the board in place. */
  function observeProgress(progress: CoordinatorProgressObservation) {
    const reads = settled?.reads;
    if (!alive || !reads || reads[0].status !== 'fulfilled' || !Number.isInteger(progress?.revision)
      || norm(progress.projectPath) !== norm(settled!.path)) return;
    const binding = reads[0].value;
    if (binding.availability !== 'available' || binding.conversationId !== progress.conversationId
      || binding.revision !== progress.bindingRevision) return;
    const key = `${binding.conversationId}:${binding.revision}`;
    const state = reads[1].status === 'fulfilled' ? reads[1].value : null;
    const shown = state?.conversationId === binding.conversationId && state.bindingRevision === binding.revision
      ? state.board?.revision ?? 0 : 0;
    if (progress.revision <= shown || (observed.binding === key && progress.revision <= observed.revision)) return;
    observed = { binding: key, revision: progress.revision };
    invalidate();
  }
  return { refresh, recover, coordinatorId, observeProgress, destroy() {
    alive = false; generation++; flight?.abort(); flight = null; pending = false; unreadInView = null;
    dropBoardCard();
    stopWake();
    window.removeEventListener('tofu:language-change', repaintLanguage);
    unsubscribe?.(); coordinatorByPath.clear(); settled = undefined; confirmedCoordinator = ''; boardListeners.clear();
    ports.sidebar.replaceChildren(); ports.canvas.replaceChildren();
  } };
}
