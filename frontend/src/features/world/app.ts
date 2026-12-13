/** Tofu office: the game-led landing workspace inside the application shell. Composes the live read-only
 * sources, the office projection and its report events, the open-plan scene, the HUD, the person panel and
 * each opened person's journal (their deliverables projection), with one requestAnimationFrame-coalesced
 * render per change. A person or a document opens that person's brief: status, open owner questions,
 * progress and files, never the transcript (owner request 2026-11-18). A lead's open question is answered
 * in its card through the shared answer control; "answer in the conversation", a merged result's Turn and
 * "full conversation" leave the office for the classic view at that place. Esc closes the panel; arrows
 * and Enter work in the office.
 * Entry point: mountWorld (returns teardown and the route hook). */
import { t } from '../../i18n';
import { createButton } from '../../ui';
import type { ChoicePorts } from '../../rich-response/choices';
import { projectBrief, type TurnRef } from './brief';
import { reportEvents } from './events';
import { createHud, type PushState } from './hud';
import { createWorldLive, type LiveTeam, type PushPort, type WorldLive } from './live';
import { createJournals } from './journal';
import { busyConversations, factQuestions, type FactsView } from './facts';
import {
  busyOf, memberPerson, newestAssignments, projectOffice, type DeskDocument, type Office, type Person, type PersonLabels, type TeamInput,
} from './model';
import { assignmentStatus } from '../project-coordination-graph';
import { createOffice } from './office';
import { createPanel, type PanelIdentity } from './panel';
import type { OpenTarget } from './scene';
import { createDeliverableOpener, runtimeOpenPorts, type DeliverableOpener } from '../lead-deliverables/open';
import { mergeDeliverable, reportDeliverable, type LeadDeliverable } from '../lead-deliverables/model';
import { mountWorldEmptySurface } from '../../surfaces/world-empty';

export type ConversationDock = 'closed' | 'brief';
/** What the world asks of the application shell; it never reaches into chat chrome itself. */
export interface WorldShell {
  /** Leave the office for this person's whole conversation in the classic view, optionally at one Turn. */
  openConversation(conversationId: string, turn: TurnRef | null): void;
  /** Leave the office for this person's conversation at one ask_human question, highlighted, with the
   * composer replying to it. */
  openQuestion(conversationId: string, question: { turnId: string; ordinal?: number; guidanceId: string }): void;
  /** The download address of a published file (artifact). */
  downloadUrl(artifactId: string): string;
  /** Ports of the shared answer control for one question's Turn (undefined: not answerable here). */
  answerPorts(conversationId: string, turnId: string): ChoicePorts | undefined;
  /** Settles a non-blocking owner question on its stated default; nothing is sent to the lead. */
  confirmDefault(conversationId: string, guidanceId: string): Promise<void>;
  dock(mode: ConversationDock): void;
  classic(): void;
  /** Optional first-run Studio Launchpad actions rendered on a clean empty office floor. */
  activateOffice?(): Promise<void> | void;
  openPaper?(): void;
  openSubscriptions?(): void;
  openEdition?(): void;
  readEditionTier?(): Promise<'self_hosted' | 'community' | 'pro' | 'lab' | 'enterprise' | null>;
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
  };
}

export function mountWorld(root: HTMLElement, shell: WorldShell, options: WorldOptions = {}) {
  const now = options.now || (() => Date.now());
  const stage = document.createElement('div');
  stage.className = 'w-stage';
  let frame = 0;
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
  const scene = createOffice({ open: target => open(target) });
  const hud = createHud({ classic: () => shell.classic(), openEdition: shell.openEdition });
  if (shell.readEditionTier) {
    void shell.readEditionTier().then(tier => {
      if (tier) hud.setEditionBadge(tier);
    }).catch(() => {});
  }
  const journals = createJournals(live.deliverables, schedule);
  const panel = createPanel({
    close: () => closePanel(),
    conversation: turn => {
      const id = panel.person();
      if (id) shell.openConversation(id, turn);
    },
    answerPorts: decision => shell.answerPorts(decision.conversationId, decision.turn.turnId),
    answerInChat: decision => shell.openQuestion(decision.conversationId, { ...decision.turn, guidanceId: decision.guidanceId }),
    answered: decision => { answered.add(answerKey(decision.conversationId, decision.guidanceId)); schedule(); },
    open: item => { deliverables.open(item); },
    downloadUrl: artifactId => shell.downloadUrl(artifactId),
    more: () => { if (activeJournal) journals.more(activeJournal.id, activeJournal.path); },
    retry: () => { if (activeJournal) journals.retry(activeJournal.id, activeJournal.path); },
    cancel: () => { if (activeJournal) journals.cancel(activeJournal.id, activeJournal.path); },
    confirmDefault: decision => shell.confirmDefault(decision.conversationId, decision.guidanceId),
  });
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
  stage.append(scene.element, empty, loader);
  root.append(hud.element, stage, panel.head, panel.body);

  function schedule() { if (!frame) frame = requestAnimationFrame(render); }

  /** The docked column lies over the right of the floor: the camera keeps its scale and frames what stays
   * visible. A column that covers the whole floor (narrow windows) hides it, so the view is left as it was. */
  function syncInsets() {
    if (panel.head.hidden) {
      scene.setInsets({ top: 0, right: 0, bottom: 0, left: 0 });
      return;
    }
    const box = stage.getBoundingClientRect();
    const edge = panel.head.getBoundingClientRect().left;
    scene.setInsets({ top: 0, right: edge > box.left ? Math.max(0, box.right - edge) : 0, bottom: 0, left: 0 });
  }
  function dock(mode: ConversationDock) {
    shell.dock(mode);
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
    const state = t(tone === 'decision' ? 'world.state.asking' : tone === 'exception' ? 'world.state.exception'
      : tone === 'working' ? 'world.state.working' : tone === 'waiting' ? 'world.state.waiting' : 'world.state.idle');
    return { team: person.role === 'worker' ? team?.name || '' : '', color: team?.color || '#d9b25f', state, tone };
  }

  let panelFocus: DeskDocument['ref'] | undefined;
  let activeJournal: { id: string; path: string } | undefined;
  let briefSignature = '';
  /** Repaints the brief only when what it shows changed, so reading, focus and selection survive live updates. */
  function showBrief(personId: string, force = false): boolean {
    const person = personOf(personId);
    if (!person) return false;
    const input = inputs.get(person.team);
    const path = input?.reports?.projectPath || person.team;
    if (activeJournal && (activeJournal.id !== personId || activeJournal.path !== path)) {
      journals.close(activeJournal.id, activeJournal.path);
    }
    activeJournal = { id: personId, path };
    const journal = journals.get(personId, path);
    // A report denial removes the report projection itself; the separate
    // deliverables read may still hold its old report row until a fresh read.
    const visibleJournal = input?.reportsDenied && journal.items.some(item => item.kind === 'report')
      ? { ...journal, items: journal.items.filter(item => item.kind !== 'report') }
      : journal;
    const brief = projectBrief(person, input, now(), panelFocus, visibleJournal);
    const who = identity(person);
    const signature = JSON.stringify([brief, who, Math.floor(now() / 60_000)]);
    if (!force && signature === briefSignature) return true;
    briefSignature = signature;
    panel.render(brief, who, now());
    return true;
  }

  /** A deliverable that is a Turn (a merged result, a report's message) is read in the classic view. */
  const deliverables = (options.deliverables || (openTurn => createDeliverableOpener(runtimeOpenPorts({ openTurn }))))(
    (conversationId, turn) => shell.openConversation(conversationId, turn));

  /** The deliverable a desk document or trophy shows: the same item the classic sidebar lists. */
  function deliverableOf(document: DeskDocument | Office['trophies'][number]): LeadDeliverable | null {
    if ('kind' in document) {
      if (document.kind !== 'deliverable' || document.ref.source !== 'lead-report') return null;
      const input = inputs.get(document.team);
      const latest = input?.reports?.latest;
      const ref = document.ref;
      return reportDeliverable({
        conversationId: ref.conversationId, turnId: ref.turnId, title: document.title, createdAt: document.at,
        content: latest?.turnId === ref.turnId ? latest.content : document.title,
        ordinal: latest?.turnId === ref.turnId ? latest.ordinal : undefined,
        projectPath: input?.reports?.projectPath || document.team,
      });
    }
    return mergeDeliverable({ assignmentId: document.ref.assignmentId, title: document.title, conversationId: document.ref.conversationId,
      turnId: document.ref.turnId, projectPath: inputs.get(document.team)?.reports?.projectPath || document.team, createdAt: 0 });
  }

  function open(target: OpenTarget) {
    if (!office) return;
    let personId = target.id;
    panelFocus = undefined;
    panelTeam = office.people.get(personId)?.team || '';
    if (target.kind === 'document') {
      // A desk document leaves the desk once read; a trophy stays on the shelf.
      const desk = [...office.documents, ...arrived].find(each => each.id === target.id);
      const source = desk || office.trophies.find(each => each.id === target.id);
      if (!source) return;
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
    if (!showBrief(personId, true)) return;
    if (target.kind === 'document') panel.body.dataset.document = target.id;
    else delete panel.body.dataset.document;
    dock('brief');
    scene.select(personId);
    panel.focus();
    schedule();
  }

  function closePanel() {
    if (activeJournal) journals.close(activeJournal.id, activeJournal.path);
    activeJournal = undefined;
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
    office = projectOffice(time, [...next.values()], labels);
    const deniedTeams = new Set(live.state.teams.filter(team => team.reports.denied).map(team => team.key));
    const leadDocuments = new Set(office.documents.map(document => document.id));
    office.documents = [...office.documents, ...arrived.filter(document => !leadDocuments.has(document.id))]
      .filter(document => !opened.has(document.id) && !deniedTeams.has(document.team));
    // Until every first read answers (a cold office facts baseline takes seconds), the office says so
    // rather than passing an empty or provisional floor off as the truth, and people fade in where they sit.
    const loading = !live.state.error && (live.state.loading
      || live.state.teams.some(team => sourcesOf(team).some(source => source.status === 'loading')));
    for (const plan of plans) scene.walk(plan, schedule, schedule);
    scene.update(office, loading);
    const onDesk = scene.documentCounts();
    const push: PushState = !shell.push ? 'offline' : shell.push.connected() ? 'live' : 'connecting';
    let working = 0, exceptions = 0;
    for (const person of office.people.values()) {
      if (person.state === 'working') working += 1;
      if (person.emphasis === 'exception') exceptions += 1;
    }
    hud.update({
      push, now: time, working, routine: office.teams.reduce((sum, team) => sum + team.routine, 0),
      reports: onDesk.reports, decisions: office.attention.decisions.length, exceptions, deliverables: onDesk.deliverables, loading,
    });
    if (panel.isOpen()) {
      const body = panel.body;
      const scroll = body.scrollTop;
      showBrief(panel.person());
      body.scrollTop = scroll;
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
        const rect = entries[0]?.contentRect;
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
    if (event.key !== 'Escape' || !panel.isOpen()) return;
    const target = event.target as HTMLElement | null;
    if (target?.closest('input, textarea, select, [contenteditable="true"]')) return;
    closePanel();
    event.preventDefault();
  }
  document.addEventListener('keydown', onKey);
  const minute = window.setInterval(schedule, 60_000);
  void live.start();

  return {
    dispose() {
      emptySurface.dispose();
      live.stop();
      journals.dispose();
      resizeObserver?.disconnect();
      scene.destroy();
      window.removeEventListener('resize', onWindowResize);
      document.removeEventListener('keydown', onKey);
      window.clearInterval(minute);
      if (frame) cancelAnimationFrame(frame);
      shell.dock('closed');
      hud.element.remove(); stage.remove(); panel.head.remove(); panel.body.remove();
    },
    route(_path: string) { schedule(); },
    office: () => office,
    /** The scene's read-only state (who rests where, who walks, the floor plan) for specifications and audits. */
    inspect: () => scene.inspect(),
  };
}
