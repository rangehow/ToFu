/**
 * Turn-local round overview and reader choices. Existing keyed tool nodes keep
 * their evidence owners; the overview never hides a mounted call.
 * No backend, transport or transcript state. Content mounting stays in Surface.
 */
import { createButton } from '../../ui';
import type { ConversationBlockViewModel, ConversationTurnViewModel } from '../presentation/conversation-view-model';
import type { GroupedTurnEntry } from '../presentation/grouped-turn-layout';
import {
  toolBlockOwnsSummary, toolBlockActivityState, selectProgramBatches, selectRoundOutline,
  type ActionActivityState, type ProgramBatchSection,
} from '../presentation/round-outline';
import { programBatchLabelParts, type ProgramBatchLabel } from '../presentation/program-batch-presentation';
import { hasAcceptedWorkUnit } from '../presentation/tool-execution-groups';
import { selectExplorationRuns, type ExplorationRun } from '../presentation/tool-row-presentation';
import { toolSummaryIdentity } from '../presentation/tool-summary-identity';
import { decorateToolSummary } from './tool-summary';
import { disclosureChevron, lineSvgIcon } from './renderers/icons';
import { setStableData as setData, setStableHidden, setStableText } from './renderers/stable-dom';
import { placeAt } from './surface-dom';

export type RoundOutlineLabel = `roundOutline.${'active' | 'background' | 'attention' | 'returned'
  | 'activity' | 'round' | 'tools' | 'search' | 'matches' | 'moreMatches' | 'previousMatches'
  | 'inspections' | 'inspectRead' | 'inspectSearch' | 'inspectCommand'}`
  | ProgramBatchLabel;
export type RoundOutlineTranslator = (key: RoundOutlineLabel, count?: number) => string;
const english: RoundOutlineTranslator = (key, n) => ({
  'roundOutline.active': 'In progress', 'roundOutline.background': `${n} in background`,
  'roundOutline.attention': 'Review details', 'roundOutline.returned': 'Response returned',
  'roundOutline.activity': 'Execution', 'roundOutline.round': `Round ${n}`,
  'roundOutline.tools': `${n} tool calls`, 'roundOutline.search': 'Find a call',
  'roundOutline.matches': `${n} matching calls`, 'roundOutline.moreMatches': 'More matches',
  'roundOutline.previousMatches': 'Previous matches',
  'roundOutline.inspections': `${n} read-only checks`,
  'roundOutline.inspectRead': `Read ${n}`, 'roundOutline.inspectSearch': `Search ${n}`,
  'roundOutline.inspectCommand': `Command ${n}`,
  'roundOutline.programs': `Programs: ${n}`, 'roundOutline.programsRunning': `${n} running`,
  'roundOutline.programsWaiting': `${n} waiting`, 'roundOutline.programsCompleted': `${n} completed`,
  'roundOutline.programsReturned': `${n} returned`,
  'roundOutline.programsHandoff': `${n} returned for model judgment`,
  'roundOutline.programsFailed': `${n} failed`, 'roundOutline.programsIncomplete': `${n} incomplete`,
})[key];

/* `revealed` is the disclosure first paint opened; a program batch that later
 * claims the block withdraws that reveal from its card. */
type MountedAction = { state: ActionActivityState; initialized?: boolean; revealed?: HTMLDetailsElement };

/** Adjacent operational leaves share a visual surface. This is decoration of
 * the mounted sequence, never grouping, reparenting or disclosure ownership.
 * Durable deliverables, authored narration and the tool panel header always
 * interrupt the surface. */
function isProcessLeaf(block: GroupedTurnEntry): boolean {
  if (block.kind === 'tool' || block.kind === 'program') return !hasAcceptedWorkUnit(block.round);
  return ['thinking', 'injections', 'system-note', 'system-note-group',
    'compaction', 'activity-event', 'activity-event-group', 'file-changes'].includes(block.kind);
}

type ProcessEdge = 'single' | 'start' | 'middle' | 'end';
const MATCHES_PER_PAGE = 20;
type RoundControls = {
  header: HTMLElement; label: HTMLElement;
  search: HTMLInputElement; results: HTMLElement; count: HTMLElement;
  previous?: HTMLButtonElement; more?: HTMLButtonElement;
  blocks: ConversationBlockViewModel[]; limit: number;
};
/* One head per multi-program batch. `choice` is the reader's explicit fold;
 * without one the batch follows its presentation default as outcomes arrive. */
type ProgramBatchControls = {
  section: ProgramBatchSection; head: HTMLButtonElement; label: HTMLElement;
  choice?: boolean; expanded: boolean; labelKey: string;
};
/* One quiet summary over a parallel burst (>=3) of settled read-only calls.
 * Members stay keyed and mounted; the fold only hides them inside the same card. */
type ExplorationRunControls = {
  run: ExplorationRun; head: HTMLButtonElement; label: HTMLElement;
  detail: HTMLElement; preview: HTMLElement; choice?: boolean; expanded: boolean; textKey: string;
};

export class RoundOutline {
  private readonly actions = new Map<string, MountedAction>();
  private readonly processEdges = new Map<string, ProcessEdge>();
  private readonly translate: RoundOutlineTranslator;
  private readonly rounds = new Map<string, RoundControls>();
  private readonly programBatches = new Map<string, ProgramBatchControls>();
  private readonly programMembers = new Map<string, ProgramBatchControls>();
  private readonly explorationRuns = new Map<string, ExplorationRunControls>();
  private readonly explorationMembers = new Map<string, ExplorationRunControls>();
  private readonly beforeBlocks = new Map<string, HTMLElement[]>();
  private completedBlocks = new WeakMap<HTMLElement, {
    block: WeakRef<ConversationBlockViewModel>;
    state: ActionActivityState;
    batched: boolean;
    label: string;
    firstChild: WeakRef<ChildNode> | null;
    childCount: number;
  }>();
  private lastUpdateTurn?: ConversationTurnViewModel;
  private lastUpdateBlocks?: ReadonlyArray<GroupedTurnEntry>;

  constructor(private readonly container: HTMLElement, translate?: RoundOutlineTranslator,
    private reveal?: (blockId: string) => void) {
    this.translate = translate ?? english;
  }

  /** Detached controls may still be held by focus/inspection code. They must
   * neither retain old tool payloads nor navigate a replacement Surface. */
  dispose(): void {
    this.reveal = undefined;
    for (const controls of this.rounds.values()) controls.blocks = [];
    this.actions.clear(); this.processEdges.clear(); this.rounds.clear();
    this.programBatches.clear(); this.programMembers.clear();
    this.explorationRuns.clear(); this.explorationMembers.clear();
    this.beforeBlocks.clear();
    this.completedBlocks = new WeakMap();
    this.lastUpdateTurn = undefined;
    this.lastUpdateBlocks = undefined;
  }

  private evidenceDisclosure(node: HTMLElement): HTMLDetailsElement | null {
    const details = node.querySelector<HTMLDetailsElement>('details');
    // A swarm panel is already the outer evidence card. Its first disclosure
    // contains task instructions, not this action's result; only its own
    // keyed controls may change internal task/history/error disclosure state.
    return details && !details.closest('.sw-panel') ? details : null;
  }

  update(turn: ConversationTurnViewModel, blocks: ReadonlyArray<GroupedTurnEntry>): void {
    if (this.lastUpdateTurn === turn && this.lastUpdateBlocks === blocks) return;
    this.lastUpdateTurn = turn;
    this.lastUpdateBlocks = blocks;
    const next = new Map<string, MountedAction>();
    this.processEdges.clear();
    if (turn.role === 'assistant') {
      const process = blocks.map(isProcessLeaf);
      blocks.forEach((block, index) => {
        if (process[index]) this.processEdges.set(block.blockId,
          process[index - 1] ? (process[index + 1] ? 'middle' : 'end')
            : (process[index + 1] ? 'start' : 'single'));
      });
      for (const block of blocks) {
        if (block.kind === 'tool-panel' || !toolBlockOwnsSummary(block)) continue;
        const item = this.actions.get(block.blockId) ?? { state: 'returned' as const };
        item.state = toolBlockActivityState(block);
        next.set(block.blockId, item);
      }
    }
    this.actions.clear();
    for (const [id, item] of next) this.actions.set(id, item);
    this.updateRounds(turn, blocks);
  }

  private updateRounds(turn: ConversationTurnViewModel, mounted: ReadonlyArray<GroupedTurnEntry>): void {
    this.beforeBlocks.clear();
    const mountedIds = new Set(mounted.map(block => block.blockId));
    const sections = selectRoundOutline(turn).filter(section => section.toolCount > 8);
    const retained = new Set(sections.map(section => section.id));
    for (const [id, controls] of this.rounds) {
      if (!retained.has(id)) {
        controls.blocks = [];
        controls.header.remove();
        this.rounds.delete(id);
      }
    }
    const byId = sections.length > 0 ? new Map(turn.blocks.map(block => [block.blockId, block])) : null;
    for (const section of sections) {
      const tools = section.blockIds.map(id => byId!.get(id)!).filter(toolBlockOwnsSummary);
      let controls = this.rounds.get(section.id);
      if (!controls) { controls = this.createControls(); this.rounds.set(section.id, controls); }
      const previous = controls.blocks;
      controls.blocks = tools;
      const nextLabel = `${this.translate('roundOutline.activity')} · ${
        this.translate('roundOutline.round', section.identity.llmRound + 1)} · ${
        this.translate('roundOutline.tools', section.toolCount)}`;
      if (controls.label.textContent !== nextLabel) controls.label.textContent = nextLabel;
      const nextTitle = [section.identity.attemptId, section.identity.taskId].filter(Boolean).join(' · ');
      if (controls.header.title !== nextTitle) controls.header.title = nextTitle;
      const nextAria = `${this.translate('roundOutline.search')} · ${
        this.translate('roundOutline.round', section.identity.llmRound + 1)}`;
      if (controls.search.getAttribute('aria-label') !== nextAria) {
        controls.search.setAttribute('aria-label', nextAria);
      }
      const first = tools.find(block => mountedIds.has(block.blockId));
      if (first) this.placeBefore(first.blockId, controls.header);
      else controls.header.remove();
      // A queued gateway call can become a program with a different block ID.
      // Keep the query and page, but reconcile hits against the current round.
      if (!controls.results.hidden && (previous.length !== tools.length
        || tools.some((block, index) => block !== previous[index]))) {
        const focused = this.container.ownerDocument.activeElement;
        const hadFocus = controls.results.contains(focused);
        this.search(controls);
        if (hadFocus && !controls.results.contains(focused)) controls.search.focus({ preventScroll: true });
      }
    }
    this.updateProgramBatches(turn, mountedIds);
    this.updateExplorationRuns(mounted, mountedIds);
  }

  private placeBefore(blockId: string, control: HTMLElement): void {
    const controls = this.beforeBlocks.get(blockId);
    if (controls) controls.push(control);
    else this.beforeBlocks.set(blockId, [control]);
  }

  /* Members stay mounted, keyed and in authored order; a fold only hides
   * them. The head sits immediately before the first mounted member. */
  private updateProgramBatches(turn: ConversationTurnViewModel, mountedIds: ReadonlySet<string>): void {
    const sections = selectProgramBatches(turn);
    const retained = new Set(sections.map(section => section.id));
    for (const [id, controls] of this.programBatches) {
      if (!retained.has(id)) { controls.head.remove(); this.programBatches.delete(id); }
    }
    this.programMembers.clear();
    for (const section of sections) {
      let controls = this.programBatches.get(section.id);
      if (!controls) { controls = this.createProgramBatch(section); this.programBatches.set(section.id, controls); }
      controls.section = section;
      controls.expanded = controls.choice ?? !section.summary.defaultCollapsed;
      this.paintProgramBatch(controls);
      for (const id of section.blockIds) this.programMembers.set(id, controls);
      const first = section.blockIds.find(id => mountedIds.has(id));
      if (first) this.placeBefore(first, controls.head);
      else controls.head.remove();
    }
  }

  private createProgramBatch(section: ProgramBatchSection): ProgramBatchControls {
    const doc = this.container.ownerDocument;
    const head = doc.createElement('button'); head.type = 'button';
    head.className = 'conversation-program-batch';
    const label = doc.createElement('span'); label.className = 'conversation-program-batch__label';
    head.append(label, disclosureChevron(doc, 'conversation-program-batch__chevron'));
    const controls: ProgramBatchControls = { section, head, label, expanded: false, labelKey: '' };
    head.addEventListener('click', () => {
      controls.choice = !controls.expanded;
      controls.expanded = controls.choice;
      this.paintProgramBatch(controls);
      const members = new Set(controls.section.blockIds);
      for (const node of this.container.querySelectorAll<HTMLElement>(':scope > [data-block-id]')) {
        if (members.has(node.dataset.blockId!)) {
          setData(node, 'programBatchFolded', controls.expanded ? undefined : 'true');
        }
      }
    });
    return controls;
  }

  private paintProgramBatch(controls: ProgramBatchControls): void {
    const { head, label, section } = controls;
    const parts = programBatchLabelParts(section.summary);
    const labelKey = JSON.stringify(parts);
    if (controls.labelKey !== labelKey) {
      controls.labelKey = labelKey;
      const doc = this.container.ownerDocument;
      label.replaceChildren(...parts.flatMap((part, index) => {
        const item = doc.createElement('span');
        if (part.status) item.dataset.programStatus = part.status;
        item.textContent = this.translate(part.key, part.count);
        return index ? [doc.createTextNode(' · '), item] : [item];
      }));
    }
    setData(head, 'attention', section.summary.attention);
    const expanded = String(controls.expanded);
    if (head.getAttribute('aria-expanded') !== expanded) head.setAttribute('aria-expanded', expanded);
    const title = [this.translate('roundOutline.round', section.identity.llmRound + 1),
      section.identity.attemptId, section.identity.taskId].filter(Boolean).join(' · ');
    if (head.title !== title) head.title = title;
    // Counts change as programs run; announce them like the tool panel label.
    if (section.summary.attention === 'active') {
      if (label.getAttribute('role') !== 'status') label.setAttribute('role', 'status');
    } else label.removeAttribute('role');
  }

  /** A search hit inside a folded batch expands it, as the reader would. */
  private unfoldProgramBatchOf(blockId: string): void {
    const controls = this.programMembers.get(blockId);
    if (controls && !controls.expanded) controls.head.click();
  }

  private updateExplorationRuns(
    mounted: ReadonlyArray<GroupedTurnEntry>,
    mountedIds: ReadonlySet<string>,
  ): void {
    const runs = selectExplorationRuns(mounted);
    const retained = new Set(runs.map(run => run.id));
    for (const [id, controls] of this.explorationRuns) {
      if (!retained.has(id)) { controls.head.remove(); this.explorationRuns.delete(id); }
    }
    this.explorationMembers.clear();
    for (const run of runs) {
      let controls = this.explorationRuns.get(run.id);
      if (!controls) {
        controls = this.createExplorationRun(run);
        this.explorationRuns.set(run.id, controls);
      }
      controls.run = run;
      controls.expanded = controls.choice ?? false;
      this.paintExplorationRun(controls);
      for (const id of run.blockIds) this.explorationMembers.set(id, controls);
      const first = run.blockIds.find(id => mountedIds.has(id));
      if (first) this.placeBefore(first, controls.head);
      else controls.head.remove();
    }
  }

  private createExplorationRun(run: ExplorationRun): ExplorationRunControls {
    const doc = this.container.ownerDocument;
    const head = doc.createElement('button');
    head.type = 'button';
    head.className = 'conversation-inspection-run';
    const glyph = doc.createElement('span');
    glyph.className = 'conversation-inspection-run__glyph';
    glyph.setAttribute('aria-hidden', 'true');
    glyph.append(lineSvgIcon(doc, ['M7 3a4 4 0 1 0 0 8 4 4 0 0 0 0-8', 'm10 10 3 3']));
    const label = doc.createElement('span');
    label.className = 'conversation-inspection-run__label';
    const detail = doc.createElement('span');
    detail.className = 'conversation-inspection-run__detail';
    const preview = doc.createElement('span');
    preview.className = 'conversation-inspection-run__preview';
    head.append(glyph, label, detail, preview,
      disclosureChevron(doc, 'conversation-inspection-run__chevron'));
    const controls: ExplorationRunControls = {
      run, head, label, detail, preview, expanded: false, textKey: '',
    };
    head.addEventListener('click', () => {
      controls.choice = !controls.expanded;
      controls.expanded = controls.choice;
      this.paintExplorationRun(controls);
      const members = new Set(controls.run.blockIds);
      for (const node of this.container.querySelectorAll<HTMLElement>(':scope > [data-block-id]')) {
        if (members.has(node.dataset.blockId!)) {
          setData(node, 'inspectionRunFolded', controls.expanded ? undefined : 'true');
        }
      }
    });
    return controls;
  }

  private paintExplorationRun(controls: ExplorationRunControls): void {
    const { run, head, label, detail, preview } = controls;
    const parts: string[] = [];
    if (run.readCount > 0) parts.push(this.translate('roundOutline.inspectRead', run.readCount));
    if (run.searchCount > 0) parts.push(this.translate('roundOutline.inspectSearch', run.searchCount));
    if (run.commandCount > 0) parts.push(this.translate('roundOutline.inspectCommand', run.commandCount));
    const previewText = run.previewTargets.join(', ');
    const textKey = `${run.blockIds.length}|${parts.join('|')}|${previewText}`;
    if (controls.textKey !== textKey) {
      controls.textKey = textKey;
      label.textContent = this.translate('roundOutline.inspections', run.blockIds.length);
      detail.textContent = parts.join(' · ');
      detail.hidden = parts.length === 0;
      preview.textContent = previewText;
      preview.hidden = !previewText;
    }
    const expanded = String(controls.expanded);
    if (head.getAttribute('aria-expanded') !== expanded) head.setAttribute('aria-expanded', expanded);
  }

  private unfoldExplorationRunOf(blockId: string): void {
    const controls = this.explorationMembers.get(blockId);
    if (controls && !controls.expanded) controls.head.click();
  }

  private createControls(): RoundControls {
    const doc = this.container.ownerDocument;
    const header = doc.createElement('div'); header.className = 'conversation-round-header';
    const label = doc.createElement('span'); label.className = 'conversation-round-label';
    const search = doc.createElement('input'); search.type = 'search';
    search.className = 'conversation-round-search';
    search.placeholder = this.translate('roundOutline.search');
    search.setAttribute('aria-label', this.translate('roundOutline.search'));
    const results = doc.createElement('div'); results.className = 'conversation-round-matches'; results.hidden = true;
    const count = doc.createElement('span'); count.setAttribute('role', 'status');
    results.append(count);
    const controls: RoundControls = { header, label, search, results, count, blocks: [], limit: MATCHES_PER_PAGE };
    header.append(label, search, results);
    search.addEventListener('input', () => { controls.limit = MATCHES_PER_PAGE; this.search(controls); });
    search.addEventListener('keydown', event => {
      if (event.key === 'Escape') { search.value = ''; this.search(controls); }
    });
    results.addEventListener('click', event => {
      const button = (event.target as Element).closest('button');
      if (!button || !controls.blocks.length || !this.container.contains(results)) return;
      if (button === controls.previous || button === controls.more) {
        controls.limit += button === controls.previous ? -MATCHES_PER_PAGE : MATCHES_PER_PAGE;
        this.search(controls);
        results.querySelector('button')?.focus();
      } else if (button.dataset.matchId) this.revealMatch(button.dataset.matchId);
    });
    return controls;
  }

  private revealMatch(blockId: string): void {
    this.unfoldProgramBatchOf(blockId);
    this.unfoldExplorationRunOf(blockId);
    this.reveal?.(blockId);
    const node = [...this.container.querySelectorAll<HTMLElement>(':scope > [data-block-id]')]
      .find(node => node.dataset.blockId === blockId);
    if (node) {
      node.tabIndex = -1;
      node.focus({ preventScroll: true });
      node.scrollIntoView?.({ block: 'center', behavior: 'instant' });
    }
  }

  private search(controls: RoundControls): void {
    const { results, count, search } = controls;
    const query = search.value.trim().toLocaleLowerCase();
    setStableHidden(results, !query);
    if (!query) {
      results.replaceChildren(count);
      setStableText(count, '');
      return;
    }
    const matches = controls.blocks.filter(block => {
      const identity = toolSummaryIdentity(block);
      return `${identity.name} ${identity.target} ${identity.intent} ${block.blockId}`.toLocaleLowerCase().includes(query);
    });
    setStableText(count, this.translate('roundOutline.matches', matches.length));
    const lastPage = Math.max(1, Math.ceil(matches.length / MATCHES_PER_PAGE));
    controls.limit = Math.min(controls.limit, lastPage * MATCHES_PER_PAGE);
    const doc = results.ownerDocument;
    const hits = new Map(Array.from(results.querySelectorAll<HTMLButtonElement>('button[data-match-id]'),
      button => [button.dataset.matchId, button]));
    const makeButton = (blockId?: string) => {
      const button = createButton({ label: '', title: blockId, variant: 'ghost', size: 'sm', wrap: true }, doc);
      if (blockId) button.dataset.matchId = blockId;
      return button;
    };
    let index = 1; // The live count stays first.
    for (const block of matches.slice(controls.limit - MATCHES_PER_PAGE, controls.limit)) {
      const identity = toolSummaryIdentity(block);
      const hit = hits.get(block.blockId) ?? makeButton(block.blockId);
      setStableText(hit, `${identity.name} · ${identity.intent}${identity.target ? ` · ${identity.target}` : ''}`);
      placeAt(results, hit, index++);
    }
    if (controls.limit > MATCHES_PER_PAGE) {
      const previous = controls.previous ??= makeButton();
      setStableText(previous, this.translate('roundOutline.previousMatches'));
      placeAt(results, previous, index++);
    }
    if (matches.length > controls.limit) {
      const more = controls.more ??= makeButton();
      setStableText(more, this.translate('roundOutline.moreMatches'));
      placeAt(results, more, index++);
    }
    while (results.childElementCount > index) results.lastElementChild!.remove();
  }

  beforeBlock(blockId: string): readonly HTMLElement[] { return this.beforeBlocks.get(blockId) ?? []; }

  /* Every commit re-patches every mounted block, several times a second while
   * a reply streams; an unchanged value is never rewritten. */
  patchBlock(node: HTMLElement, block: ConversationBlockViewModel): void {
    const item = this.actions.get(block.blockId);
    const batch = this.programMembers.get(block.blockId);
    const exploration = this.explorationMembers.get(block.blockId);
    setData(node, 'deliverable', String(block.kind === 'text' && block.deliverable));
    setData(node, 'processEdge', this.processEdges.get(block.blockId));
    setData(node, 'toolSummary', item ? 'self-contained' : undefined);
    setData(node, 'actionState', item?.state);
    setData(node, 'programBatch', batch?.section.id);
    setData(node, 'programBatchFolded', batch && !batch.expanded ? 'true' : undefined);
    setData(node, 'inspectionRun', exploration?.run.id);
    setData(node, 'inspectionRunFolded', exploration && !exploration.expanded ? 'true' : undefined);
  }

  completeBlock(node: HTMLElement, block: ConversationBlockViewModel): void {
    decorateToolSummary(node, block);
    const item = this.actions.get(block.blockId);
    if (!item) return;
    const batched = this.programMembers.has(block.blockId);
    const nextStateText = item.state === 'returned' ? '' : this.translate(`roundOutline.${item.state}`, 1);
    const prev = this.completedBlocks.get(node);
    if (item.initialized && !(item.revealed && batched)
        && prev
        && prev.block.deref() === block
        && prev.state === item.state
        && prev.batched === batched
        && prev.label === nextStateText
        && (prev.firstChild ? prev.firstChild.deref() : null) === node.firstChild
        && prev.childCount === node.childNodes.length) {
      return;
    }
    if (!item.initialized) {
      // A program batch head summarizes its members, so none opens here; a
      // program card's presenter still reveals its own failure.
      const details = batched ? null : this.evidenceDisclosure(node);
      // Actionable evidence opens on first paint, except generic raw failures:
      // their concise diagnostic is already visible in the sole summary. Keep
      // raw envelopes folded; replays never override the reader's choice.
      if (details && item.state !== 'returned'
          && details.dataset.toolFailureEvidence !== 'collapsed') {
        details.open = true;
        item.revealed = details;
      }
      item.initialized = true;
    } else if (item.revealed && batched) {
      // A live round announces its programs one by one, so the first one
      // painted alone. Once siblings join, the batch head carries its
      // attention; a failure keeps its reveal.
      if (item.state !== 'attention') item.revealed.open = false;
      item.revealed = undefined;
    }
    // Generic results otherwise lack a verdict. Merge it into their sole row;
    // commands, approvals and rich warning cards already own explicit states.
    const summary = node.querySelector<HTMLElement>('[data-action-summary], .ptool-result-header');
    const prior = summary?.querySelector<HTMLElement>('.conversation-action-state');
    if (!summary || item.state === 'returned' || summary.querySelector(
      '.ptool-badge:not([hidden]), .ptool-cmd-status, .ptc-status, .hg-badge, .sw-status-pill, .conversation-tool-card__chip:not([hidden])')) {
      prior?.remove();
      this.completedBlocks.set(node, {
        block: new WeakRef(block),
        state: item.state,
        batched,
        label: nextStateText,
        firstChild: node.firstChild ? new WeakRef(node.firstChild) : null,
        childCount: node.childNodes.length,
      });
      return;
    }
    const state = prior ?? node.ownerDocument.createElement('span');
    if (!prior) state.className = 'conversation-action-state';
    if (state.dataset.state !== item.state) state.dataset.state = item.state;
    if (state.textContent !== nextStateText) state.textContent = nextStateText;
    if (item.state === 'active') {
      if (state.getAttribute('role') !== 'status') state.setAttribute('role', 'status');
    } else if (state.hasAttribute('role')) {
      state.removeAttribute('role');
    }
    if (!prior) summary.append(state);
    this.completedBlocks.set(node, {
      block: new WeakRef(block),
      state: item.state,
      batched,
      label: nextStateText,
      firstChild: node.firstChild ? new WeakRef(node.firstChild) : null,
      childCount: node.childNodes.length,
    });
  }
}
