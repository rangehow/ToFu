// @vitest-environment jsdom
/**
 * Cross-layer Rust-to-Frontend Golden E2E contract & real DOM rendering suite.
 *
 * Loads the REAL Rust-generated golden fixture produced by:
 *   `packages/tofu-server/tests/golden_streaming_e2e.rs`
 *   -> `frontend/src/conversation/__fixtures__/rust-engine-streaming-golden.json`
 *
 * Verifies every scenario end-to-end without weakening any boundary:
 *   1. Strict `conversation-sync.generated.ts` JSON-schema validation on every
 *      snapshot, turn read, and live SSE event frame (zero undeclared fields).
 *   2. Frame-by-frame live SSE replay through `createTurnStore` (zero revision
 *      gaps / zero sequence gaps) -> `selectConversationViewModel` ->
 *      `selectTurnBlocks` -> `groupedTurnLayout` -> `selectRoundOutline` ->
 *      `selectProgramBatches`.
 *   3. Real mounted `createConversationSurface` + `createClassicConversationRenderers`
 *      wired to the REAL `frontend/src/runtime/sections/ui/tool_rounds.js` and
 *      `frontend/src/runtime/sections/main/conversation_turn_store.js`
 *      (`renderToolBlockHtml`) + real TypeScript presenters in `node:vm`.
 *   4. DOM assertions at BOTH live streaming ticks (`turn.status === "running"`),
 *      immediately after `terminal_settlement`, and on fresh snapshot hydration.
 */
import { describe, expect, it, vi } from 'vitest';
import {
  assertConversationSyncSchema,
  decodeConversationSyncEvent,
  decodeConversationSyncSnapshot,
  type AttemptEvent,
  type ConversationSyncEvent,
  type ConversationSyncSnapshot,
  type ConversationTurnRead,
  type TurnProjectionChange,
  type TurnRecord,
} from '../api/conversation-sync.generated';
import { t } from '../i18n';
import { iconHtml } from '../icons';
import { escapeHtml } from '../html-safety';
import { normalizeTokenUsage } from '../token-usage';
import { presentTurnExecutionTiming } from './presentation/turn-finish';
import {
  createTurnStore,
  type TurnSnapshotInput,
  type TurnState,
} from './domain/turn-store';
import {
  selectConversationViewModel,
  type ConversationBlockViewModel,
  type ConversationTurnViewModel,
} from './presentation/conversation-view-model';
import { selectTurnBlocks } from './presentation/view-model/turn-blocks';
import { groupedTurnLayout } from './presentation/grouped-turn-layout';
import {
  selectProgramBatches,
  selectRoundOutline,
} from './presentation/round-outline';
import { isBatchExecutionGateway } from './presentation/execution-gateway';
import {
  computeExecutionBatches,
  isActiveToolStatus,
  presentToolExecutionPanel,
  siblingTitleDiscriminators,
  shouldCollapseToolBatch,
  summarizeToolAttention,
  toolExecutionLlmRound,
  toolGroupRoundDisplay,
  toolGroupRoundNumber,
  toolGroupRoundTitle,
} from './presentation/tool-execution-groups';
import {
  EXPLICIT_TOOL_ROUND_DISPLAY_NAMES,
  explicitToolRoundDisplay,
  imageGenerationMode,
  isBrowserToolRound,
  isCodeExecutionToolRound,
  isConversationMetadataToolRound,
  isFetchToolRound,
  isMotionToolRound,
  isProgramToolRound,
  isProjectToolRound,
  isSearchToolRound,
  isSwarmToolRound,
  isToolSearchRound,
  programDisplayValue,
  toolRoundDisplay,
  toolRoundIconKey,
} from './presentation/tool-round-presentation';
import {
  TOOL_ROUND_CHEVRON_RIGHT_SVG,
  toolRoundSvg,
} from './presentation/tool-round-icons';
import { renderMcpResourceLinks } from './presentation/mcp-resource-links';
import { createToolHeaderPresentation } from './presentation/tool-header-presentation';
import { createToolResultPresentation } from './presentation/tool-result-presentation';
import { createToolCardPresentation } from './ui/tool-cards';
import { createToolSearchPresentation } from './presentation/tool-search-presentation';
import { createToolImagePresentation } from './presentation/tool-image-presentation';
import { createToolBrowserExecutionPresentation } from './presentation/tool-browser-execution-presentation';
import {
  commandExecutionTiming,
  createToolCommandExecutionPresentation,
} from './presentation/tool-command-execution-presentation';
import { createToolApprovalPresentation } from './presentation/tool-approval-presentation';
import { createToolInjectionPresentation } from './presentation/tool-injection-presentation';
import { createToolHumanGuidancePresentation } from './presentation/tool-human-guidance-presentation';
import { createWriteGateRefusalPresentation } from './presentation/write-gate-refusal';
import { stripNoTranslateTags } from './presentation/shell-localization';
import {
  contextNoteDisplayKind,
  isContextInjectionNote,
  sameContextNoteScope,
} from './presentation/context-note-grouping';
import {
  contextNoteFacet,
  contextNoteTextRuns,
} from './presentation/context-note-presentation';
import { createToolGroupPresentation } from './ui/tool-groups/index';
import {
  isSupersededToolOrphan,
  projectChecklistHistory,
  renderToolSegmentTimeline,
} from './ui/segment-timeline/index';
import { programExecutionCardHtml } from './ui/program-execution-card';
import { createConversationSurface } from './ui/conversation-surface';
import { createClassicConversationRenderers } from './ui/classic-conversation-renderers';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: 'utf8'): string;
}>('node:fs');
const { resolve, join } = await vi.importActual<{
  resolve(...parts: string[]): string;
  join(...parts: string[]): string;
}>('node:path');
const { fileURLToPath } = await vi.importActual<{
  fileURLToPath(url: string): string;
}>('node:url');
const vm = await vi.importActual<{
  createContext(sandbox: Record<string, unknown>): Record<string, unknown>;
  runInContext(code: string, context: Record<string, unknown>): unknown;
}>('node:vm');

const repoRoot = resolve(fileURLToPath(import.meta.url), '../../../..');
const fixturePath = join(
  repoRoot,
  'frontend/src/conversation/__fixtures__/rust-engine-streaming-golden.json',
);

interface CapturedSseFrame {
  event: string;
  id: string;
  data: unknown;
}

interface GoldenScenarioFixture {
  conversationId: string;
  turnId: string;
  humanTurnId?: string;
  attemptId: string;
  initialSnapshot: unknown;
  liveEvents: CapturedSseFrame[];
  legacyUpsertSseEvents?: CapturedSseFrame[];
  settledSnapshot: unknown;
  settledTurnRead: unknown;
  legacyInputTurnRead?: unknown;
  sqliteSettledSnapshot?: unknown;
  sqliteSettledTurnRead?: unknown;
  lazyToolResults?: Record<string, unknown>;
  interruptedSnapshot?: unknown;
}

interface GoldenFixtureFile {
  format: string;
  scenarios: Record<string, GoldenScenarioFixture>;
}

const goldenFixture: GoldenFixtureFile = JSON.parse(
  readFileSync(fixturePath, 'utf8'),
) as GoldenFixtureFile;

// ── Real `tool_rounds.js` + `conversation_turn_store.js` VM Runtime Harness ──

interface RealToolRuntimePorts {
  renderToolBlockHtml(
    block: Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>,
    turn: ConversationTurnViewModel,
  ): string;
}

function loadRealToolRoundsRuntime(): RealToolRuntimePorts {
  const toolRoundsSource = readFileSync(
    join(repoRoot, 'frontend/src/runtime/sections/ui/tool_rounds.js'),
    'utf8',
  );
  const turnStoreSource = readFileSync(
    join(repoRoot, 'frontend/src/runtime/sections/main/conversation_turn_store.js'),
    'utf8',
  );
  const startMarker = '  renderToolBlockHtml(block, turn) {';
  const endMarker = '  renderInjectionBlockHtml(';
  const start = turnStoreSource.indexOf(startMarker);
  const end = turnStoreSource.indexOf(endMarker, start);
  if (start < 0 || end < 0) {
    throw new Error('Could not locate renderToolBlockHtml in conversation_turn_store.js');
  }
  const renderToolBlockSnippet = turnStoreSource.slice(start, end);

  const renderMarkdown = (source: string): string => `<p>${escapeHtml(String(source ?? ''))}</p>`;
  const writeGateRefusal = createWriteGateRefusalPresentation({ translate: t, iconHtml });
  const headerPres = createToolHeaderPresentation({ translate: t, writeGateRefusal });
  const resultPres = createToolResultPresentation({
    renderMarkdown,
    translate: t,
    writeGateRefusal,
  });
  const cardPres = createToolCardPresentation({
    translate: t,
    markdown: renderMarkdown,
    conversationTitle: () => '',
    debugEnabled: () => false,
    assignmentConversation: async () => '',
    lookupConversationTitle: async () => '',
    translationTarget: () => '',
    translateText: async (src) => src,
  });
  const searchPres = createToolSearchPresentation({ translate: t, iconHtml });
  const imagePres = createToolImagePresentation({ translate: t, iconHtml });
  const browserPres = createToolBrowserExecutionPresentation({ translate: t });
  const cmdPres = createToolCommandExecutionPresentation({ translate: t });
  const approvalPres = createToolApprovalPresentation({ translate: t });
  const injectionPres = createToolInjectionPresentation({
    translate: t,
    renderMarkdown,
    iconHtml,
    resolveConversationTitle: () => '',
    resolveMediaUrl: (url) => url,
  });
  const guidancePres = createToolHumanGuidancePresentation({
    translate: t,
    renderMarkdown,
  });

  const sandbox: Record<string, unknown> = {
    console,
    Date,
    Math,
    JSON,
    Object,
    Array,
    Map,
    Set,
    WeakMap,
    Number,
    String,
    Boolean,
    RegExp,
    Error,
    Promise,
    setTimeout: () => 0,
    clearTimeout: () => {},
    document: {
      hidden: false,
      visibilityState: 'visible',
      addEventListener: () => {},
      removeEventListener: () => {},
    },
    window: undefined,
    Element: class {},
    navigator: {},
    runtimeScope: Object.create(null),
    t,
    Icon: iconHtml,
    escapeHtml,
    renderMarkdown,
    stripNoTranslateTags,
    isBatchExecutionGateway,
    isActiveToolStatus,
    computeExecutionBatches,
    presentToolExecutionPanel,
    siblingTitleDiscriminators,
    shouldCollapseToolBatch,
    summarizeToolAttention,
    toolGroupRoundDisplay,
    toolGroupRoundNumber,
    toolGroupRoundTitle,
    toolExecutionLlmRound,
    createToolGroupPresentation,
    handleToolExecutionDisclosureClick: () => {},
    handleToolCardClick: () => {},
    projectChecklistHistory,
    isSupersededToolOrphan,
    renderToolSegmentTimeline,
    EXPLICIT_TOOL_ROUND_DISPLAY_NAMES,
    explicitToolRoundDisplay,
    imageGenerationMode,
    isBrowserToolRound,
    isCodeExecutionToolRound,
    isConversationMetadataToolRound,
    isFetchToolRound,
    isMotionToolRound,
    isProgramToolRound,
    isProjectToolRound,
    isSearchToolRound,
    isSwarmToolRound,
    isToolSearchRound,
    programDisplayValue,
    toolRoundDisplay,
    toolRoundIconKey,
    programExecutionCardHtml,
    TOOL_ROUND_CHEVRON_RIGHT_SVG,
    toolRoundSvg,
    renderMcpResourceLinks,
    toolHeaderQueryText: headerPres.queryText,
    renderToolArtifactHeaderHtml: headerPres.artifactHeaderHtml,
    renderRepoMapHeaderHtml: headerPres.repoMapHeaderHtml,
    renderToolHeaderBadgeHtml: headerPres.renderBadgeHtml,
    toolResultPresentation: resultPres,
    renderToolResultCompactionLabelHtml: resultPres.renderCompactionLabelHtml,
    renderWriteToolResultHtml: resultPres.renderWriteResultHtml,
    renderGenericToolResultHtml: resultPres.renderGenericResultHtml,
    toolCardPresentation: cardPres,
    renderToolSearchHtml: searchPres.renderSearchHtml,
    renderToolImageHtml: imagePres.renderImageHtml,
    renderToolBrowserExecutionHtml: browserPres.renderBrowserExecutionHtml,
    renderRunningToolCommandHtml: cmdPres.renderRunningCommandHtml,
    renderSettledToolCommandHtml: cmdPres.renderSettledCommandHtml,
    commandExecutionTiming,
    renderToolApprovalHtml: approvalPres.renderApprovalHtml,
    renderToolInjectionHtml: injectionPres.renderInjectionHtml,
    renderToolHumanGuidanceHtml: guidancePres.renderGuidanceHtml,
    isContextInjectionNote,
    contextNoteDisplayKind,
    sameContextNoteScope,
    contextNoteFacet,
    contextNoteTextRuns,
    createDemandScopedPresentationTicker: () => ({ demand() {}, stop() {} }),
    humanGuidancePresentation: {
      decorate: (_cid: string, round: Record<string, unknown>) => round,
    },
    getToolRoundsFromMsg: (msg: { toolRounds?: unknown[] }) => msg?.toolRounds ?? [],
  };

  vm.createContext(sandbox);
  vm.runInContext(toolRoundsSource, sandbox);
  vm.runInContext(`globalThis.__goldenPorts = {${renderToolBlockSnippet}};`, sandbox);
  return sandbox.__goldenPorts as RealToolRuntimePorts;
}

const realToolRuntime = loadRealToolRoundsRuntime();

// ── Live SSE Replay + Dual Surface Harness ───────────────────────────────────

interface LiveTickCapture {
  syncSeq: number;
  eventType: string;
  attemptEventType: string;
  updateKind: string;
  turnStatus: string;
  html: string;
  textContent: string;
  activeSpinners: number;
  toolHeaders: string[];
  hasBareExecuteHeader: boolean;
  hasFallbackToolCard: boolean;
  ptcCardCount: number;
  hasErrChip: boolean;
  hasFailedBadge: boolean;
  hasNoResultsWarning: boolean;
}

interface ReplayResult {
  initialSnapshot: ConversationSyncSnapshot;
  settledSnapshot: ConversationSyncSnapshot;
  settledTurnRead: ConversationTurnRead;
  liveState: TurnState;
  liveTicks: LiveTickCapture[];
  runningTicks: LiveTickCapture[];
  postSettlementHtml: string;
  postSettlementContainer: HTMLElement;
  freshSnapshotHtml: string;
  freshSnapshotContainer: HTMLElement;
  cleanup(): void;
}

function collectToolHeaders(container: HTMLElement): string[] {
  const headers: string[] = [];
  container.querySelectorAll('.ptool-text').forEach((el) => {
    const txt = (el.textContent ?? '').trim();
    if (txt) headers.push(txt);
  });
  return headers;
}

function hasBareExecuteLabel(container: HTMLElement): boolean {
  for (const selector of [
    '.ptool-text',
    '.ptool-line summary',
    '.conversation-tool-summary',
    'details > summary',
    '[data-renderer-mode="fallback"] summary',
  ]) {
    const nodes = container.querySelectorAll(selector);
    for (const node of Array.from(nodes)) {
      const txt = (node.textContent ?? '').trim();
      if (/^execute(\s|$)/i.test(txt) || /^execute\b/i.test(txt)) return true;
    }
  }
  return false;
}

function createMountedSurface(): {
  container: HTMLElement;
  surface: ReturnType<typeof createConversationSurface>;
} {
  const container = document.createElement('main');
  document.body.appendChild(container);
  const renderers = createClassicConversationRenderers({
    renderSafeMarkdownHtml: (source) => `<p>${escapeHtml(source)}</p>`,
    localizedText: (key, fallback, values) => {
      const translateDynamic = t as (
        k: string,
        params?: Readonly<Record<string, string | number>>,
      ) => string;
      const resolved = translateDynamic(key, values);
      return resolved && resolved !== key ? resolved : fallback;
    },
    renderToolBlockHtml: (block, turn) =>
      realToolRuntime.renderToolBlockHtml(
        block as Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>,
        turn,
      ),
  });
  const surface = createConversationSurface(container, renderers);
  return { container, surface };
}

function validateAndApplySseFrame(
  store: ReturnType<typeof createTurnStore>,
  frame: CapturedSseFrame,
  expectedSyncSeq: number,
): { event: ConversationSyncEvent; attemptEventType: string; updateKind: string } {
  const event = decodeConversationSyncEvent(frame.data);
  expect(frame.id).toBeTruthy();

  if (event.type === 'sync.heartbeat' || event.type === 'sync.reset_required') {
    return { event, attemptEventType: '', updateKind: '' };
  }

  expect(event.syncSeq).toBe(expectedSyncSeq);
  const payload = (event.payload ?? {}) as Record<string, unknown>;
  expect(payload.requiresSnapshot).not.toBe(true);

  if (event.type === 'attempt.event') {
    const attemptEvent = assertConversationSyncSchema<AttemptEvent>(
      'AttemptEvent',
      payload.event,
    );
    store.dispatch({ type: 'event', event: attemptEvent });
    const inner = (attemptEvent.payload ?? {}) as Record<string, unknown>;
    return {
      event,
      attemptEventType: attemptEvent.type,
      updateKind: typeof inner.updateKind === 'string' ? inner.updateKind : '',
    };
  }

  if (event.type === 'turn.upsert' || event.type === 'turn.patch' || event.type === 'turn.deleted') {
    const turnPatches = Array.isArray(payload.turnPatches)
      ? payload.turnPatches.map((change) =>
        assertConversationSyncSchema<TurnProjectionChange>('TurnProjectionChange', change))
      : [];
    store.dispatch({
      type: 'snapshot',
      snapshot: {
        conversationRevision: Number(payload.conversationRevision ?? 0),
        turns: Array.isArray(payload.turns) ? (payload.turns as TurnRecord[]) : [],
        turnPatches,
        attempts: Array.isArray(payload.attempts) ? payload.attempts : [],
        queueItemUpserts: Array.isArray(payload.queueItemUpserts) ? payload.queueItemUpserts : [],
        removedQueueIds: Array.isArray(payload.removedQueueIds)
          ? (payload.removedQueueIds as string[]) : [],
        deletedTurnIds: Array.isArray(payload.deletedTurnIds)
          ? (payload.deletedTurnIds as string[]) : [],
      } as TurnSnapshotInput,
    });
    return { event, attemptEventType: '', updateKind: '' };
  }

  throw new Error(`Unexpected SSE change type: ${event.type}`);
}

function replayGoldenScenario(scenarioName: string): ReplayResult {
  const scenario = goldenFixture.scenarios[scenarioName];
  expect(scenario, `missing scenario ${scenarioName} in golden fixture`).toBeDefined();

  // 1. Strict schema validation of snapshots & turn.read.
  const initialSnapshot = decodeConversationSyncSnapshot(scenario.initialSnapshot);
  const settledSnapshot = decodeConversationSyncSnapshot(scenario.settledSnapshot);
  const settledTurnRead = assertConversationSyncSchema<ConversationTurnRead>(
    'ConversationTurnRead',
    scenario.settledTurnRead,
  );

  // 2. Mount live Surface backed by real TurnStore with fail-fast resync trap.
  const resyncGaps: string[] = [];
  const store = createTurnStore(scenario.conversationId, {
    async fetchSnapshot() {
      resyncGaps.push('unexpected_resync_triggered');
      return null;
    },
    onResyncError(err) {
      resyncGaps.push(String(err));
    },
  });

  const liveMount = createMountedSurface();
  const freshMount = createMountedSurface();

  // Hydrate initial pre-run snapshot.
  store.dispatch({
    type: 'snapshot',
    snapshot: { ...initialSnapshot, authoritativeFull: true } as unknown as TurnSnapshotInput,
  });
  liveMount.surface.render(selectConversationViewModel(store.getState()));

  const liveTicks: LiveTickCapture[] = [];
  let expectedSyncSeq = initialSnapshot.syncSeq + 1;

  for (const frame of scenario.liveEvents) {
    const { event, attemptEventType, updateKind } = validateAndApplySseFrame(
      store,
      frame,
      expectedSyncSeq,
    );
    if (event.type !== 'sync.heartbeat' && event.type !== 'sync.reset_required') {
      expectedSyncSeq = event.syncSeq + 1;
    }

    const state = store.getState();
    const vm = selectConversationViewModel(state);
    const assistantTurn = state.turnsById[scenario.turnId] as TurnRecord | undefined;
    expect(assistantTurn, `assistant turn ${scenario.turnId} missing at syncSeq=${expectedSyncSeq - 1}`).toBeDefined();

    // Exercise ALL presentation selectors on every live frame!
    const blocks = selectTurnBlocks(assistantTurn!);
    expect(Array.isArray(blocks)).toBe(true);
    const vmTurn = vm.mainLane.turns.find((item) => item.turnId === scenario.turnId);
    expect(vmTurn).toBeDefined();
    groupedTurnLayout(vmTurn!);
    selectRoundOutline(vmTurn!);
    selectProgramBatches(vmTurn!);

    // Render into REAL DOM surface on every tick.
    liveMount.surface.render(vm);

    const html = liveMount.container.innerHTML;
    const textContent = liveMount.container.textContent ?? '';
    const activeSpinners = liveMount.container.querySelectorAll('.ptool-spinner').length;
    const errChips = liveMount.container.querySelectorAll('.ptool-line-status--err').length;
    const failedBadges = liveMount.container.querySelectorAll(
      '.ptool-badge-error, .ptool-cmd-fail, .ptc-status-error',
    ).length;

    liveTicks.push({
      syncSeq: expectedSyncSeq - 1,
      eventType: event.type,
      attemptEventType,
      updateKind,
      turnStatus: assistantTurn!.status,
      html,
      textContent,
      activeSpinners,
      toolHeaders: collectToolHeaders(liveMount.container),
      hasBareExecuteHeader: hasBareExecuteLabel(liveMount.container),
      hasFallbackToolCard:
        liveMount.container.querySelectorAll('.conversation-block--tool[data-renderer-mode="fallback"]').length > 0,
      ptcCardCount: liveMount.container.querySelectorAll('.ptc-card').length,
      hasErrChip: errChips > 0,
      hasFailedBadge: failedBadges > 0,
      hasNoResultsWarning: /no results/i.test(textContent),
    });
  }

  // Zero projection revision gaps or unknown-turn resyncs allowed during SSE replay!
  expect(resyncGaps).toEqual([]);
  expect(expectedSyncSeq - 1).toBe(settledSnapshot.syncSeq);

  const postSettlementHtml = liveMount.container.innerHTML;

  // 3. Hydrate a completely fresh Surface from `settledSnapshot` (cold page reload).
  const freshStore = createTurnStore(scenario.conversationId);
  freshStore.dispatch({
    type: 'snapshot',
    snapshot: { ...settledSnapshot, authoritativeFull: true } as unknown as TurnSnapshotInput,
  });
  freshMount.surface.render(selectConversationViewModel(freshStore.getState()));
  const freshSnapshotHtml = freshMount.container.innerHTML;

  return {
    initialSnapshot,
    settledSnapshot,
    settledTurnRead,
    liveState: store.getState(),
    liveTicks,
    runningTicks: liveTicks.filter((tick) => tick.turnStatus === 'running'),
    postSettlementHtml,
    postSettlementContainer: liveMount.container,
    freshSnapshotHtml,
    freshSnapshotContainer: freshMount.container,
    cleanup() {
      liveMount.surface.dispose();
      liveMount.container.remove();
      freshMount.surface.dispose();
      freshMount.container.remove();
    },
  };
}

function expandClosedToolPanels(container: HTMLElement): void {
  const toggles = Array.from(
    container.querySelectorAll<HTMLElement>('[data-conversation-tool-panel="toggle"]'),
  );
  for (const toggle of toggles) {
    if (toggle.getAttribute('aria-expanded') === 'false') {
      toggle.click();
    }
  }
}

/**
 * Normalize minor structural/whitespace details to compare live-settled DOM
 * against fresh snapshot-hydrated DOM semantically and structurally.
 */
function assertLiveAndFreshDomMatch(replay: ReplayResult): void {
  // Active spinners and "Waiting to start" cards must clear IMMEDIATELY on terminal_settlement.
  expect(replay.postSettlementContainer.querySelectorAll('.ptool-spinner').length).toBe(0);
  expect(replay.postSettlementContainer.textContent ?? '').not.toContain('Waiting to start');
  // Every rendered tool block must use the real rich renderer (never a degraded fallback card).
  expect(
    replay.postSettlementContainer.querySelectorAll('.conversation-block--tool[data-renderer-mode="fallback"]').length,
  ).toBe(0);
  expect(
    replay.freshSnapshotContainer.querySelectorAll('.conversation-block--tool[data-renderer-mode="fallback"]').length,
  ).toBe(0);

  // Compare rendered turn blocks (blockIds, kinds, tool headers, visible text) between
  // live post-settlement DOM and cold snapshot reload DOM!
  const extractBlocks = (root: HTMLElement) =>
    Array.from(root.querySelectorAll<HTMLElement>('[data-block-id]')).map((el) => ({
      blockId: el.dataset.blockId ?? '',
      className: el.className,
      text: (el.textContent ?? '').replace(/\s+/g, ' ').trim(),
    }));

  expect(extractBlocks(replay.postSettlementContainer)).toEqual(
    extractBlocks(replay.freshSnapshotContainer),
  );
}

// ── Test Suite ───────────────────────────────────────────────────────────────

describe('Rust-to-Frontend Golden Streaming E2E Contract & Real DOM Suite', () => {
  it('validates fixture header and strict contract schema across all 7 scenarios', () => {
    expect(goldenFixture.format).toBe('tofu.golden-streaming-e2e/v1');
    const expectedScenarios = [
      'execute_json_batch',
      'execute_js_ptc_program',
      'direct_readonly_and_search_tools',
      'direct_mutating_command_and_edit',
      'multi_round_narration_and_storage_parity',
      'schema_rejection_and_legacy_initiator',
      'telemetry_usage_cost_and_interrupted_accounting',
    ];
    expect(Object.keys(goldenFixture.scenarios).sort()).toEqual([...expectedScenarios].sort());

    for (const name of expectedScenarios) {
      const s = goldenFixture.scenarios[name];
      decodeConversationSyncSnapshot(s.initialSnapshot);
      decodeConversationSyncSnapshot(s.settledSnapshot);
      assertConversationSyncSchema<ConversationTurnRead>('ConversationTurnRead', s.settledTurnRead);
      expect(s.liveEvents.length).toBeGreaterThan(0);
      for (const frame of s.liveEvents) {
        const ev = decodeConversationSyncEvent(frame.data);
        if (ev.type === 'attempt.event') {
          const payload = ev.payload as Record<string, unknown>;
          assertConversationSyncSchema<AttemptEvent>('AttemptEvent', payload.event);
        }
      }
    }
  });

  it('Scenario 1 (execute_json_batch): ZERO bare Execute headers in live & settled DOM; real children + final answer after tools', () => {
    const replay = replayGoldenScenario('execute_json_batch');
    try {
      expect(replay.runningTicks.length).toBeGreaterThanOrEqual(4);

      // EVERY live streaming tick must have ZERO bare "Execute" headers and ZERO degraded fallback cards!
      for (const tick of replay.runningTicks) {
        expect(
          tick.hasBareExecuteHeader,
          `bare "Execute" label appeared at live syncSeq=${tick.syncSeq}: headers=${JSON.stringify(tick.toolHeaders)}`,
        ).toBe(false);
        expect(
          tick.hasFallbackToolCard,
          `degraded fallback tool card appeared at live syncSeq=${tick.syncSeq}`,
        ).toBe(false);
        expect(tick.hasErrChip, `unexpected error chip during live streaming at syncSeq=${tick.syncSeq}`).toBe(false);
      }

      // Settled live DOM matches fresh snapshot reload DOM immediately upon settlement!
      assertLiveAndFreshDomMatch(replay);

      // Expand the settled tool panel on both live and cold-reload surfaces to verify all tool rows!
      expandClosedToolPanels(replay.postSettlementContainer);
      expandClosedToolPanels(replay.freshSnapshotContainer);

      // Settled live DOM & cold snapshot reload DOM: ZERO bare "Execute" labels!
      expect(hasBareExecuteLabel(replay.postSettlementContainer)).toBe(false);
      expect(hasBareExecuteLabel(replay.freshSnapshotContainer)).toBe(false);

      // Real child tool headers ARE present in rendered DOM!
      const settledText = replay.postSettlementContainer.textContent ?? '';
      expect(settledText).toContain('alpha.txt');
      expect(settledText).toContain('GOLDEN_MARKER');
      expect(settledText).toContain('summary.txt');
      expect(settledText).toContain('Batched workspace check and summary write completed.');

      // Final answer appears AFTER tools in DOM!
      const allBlocks = Array.from(
        replay.postSettlementContainer.querySelectorAll<HTMLElement>('[data-block-id]'),
      );
      let lastToolIdx = -1;
      let terminalTextIdx = -1;
      allBlocks.forEach((el, idx) => {
        if (el.className.includes('conversation-block--tool')) {
          lastToolIdx = idx;
        }
        if (el.dataset.blockId === 'text:terminal') {
          terminalTextIdx = idx;
        }
      });
      expect(lastToolIdx).toBeGreaterThanOrEqual(0);
      expect(terminalTextIdx).toBeGreaterThan(lastToolIdx);

      // Grouped layout counts ONLY the 3 real children (NEVER the 2 hidden outer `execute` gateways)!
      const settledVmTurn = selectConversationViewModel(replay.liveState).mainLane.turns.find(
        (item) => item.turnId === goldenFixture.scenarios.execute_json_batch.turnId,
      )!;
      const layout = groupedTurnLayout(settledVmTurn);
      expect(layout?.panel?.toolCount).toBe(3);
      expect(layout?.panel?.errorCount).toBe(0);
      expect(selectRoundOutline(settledVmTurn).length).toBe(1);

      // Expanded settled live DOM ALSO matches expanded fresh snapshot reload DOM!
      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
    }
  });

  it('Scenario 2 (execute_js_ptc_program): ZERO bare Execute cards; real .ptc-card, JS code, parent-child rows, and needs_model observation banner', () => {
    const replay = replayGoldenScenario('execute_js_ptc_program');
    try {
      expect(replay.runningTicks.length).toBeGreaterThanOrEqual(4);

      // ZERO bare "Execute" labels, ZERO fallback cards, and ZERO duplicate PTC cards across EVERY live tick!
      for (const tick of replay.runningTicks) {
        expect(
          tick.hasBareExecuteHeader,
          `bare "Execute" label appeared in PTC live tick syncSeq=${tick.syncSeq}`,
        ).toBe(false);
        expect(
          tick.hasFallbackToolCard,
          `degraded fallback card appeared in PTC live tick syncSeq=${tick.syncSeq}`,
        ).toBe(false);
        expect(
          tick.ptcCardCount,
          `duplicate PTC cards appeared in live tick syncSeq=${tick.syncSeq}`,
        ).toBeLessThanOrEqual(2);
      }
      assertLiveAndFreshDomMatch(replay);
      expandClosedToolPanels(replay.postSettlementContainer);
      expandClosedToolPanels(replay.freshSnapshotContainer);

      expect(hasBareExecuteLabel(replay.postSettlementContainer)).toBe(false);
      expect(hasBareExecuteLabel(replay.freshSnapshotContainer)).toBe(false);

      // Real programExecutionCardHtml `.ptc-card` renders for BOTH programs!
      const ptcCards = replay.postSettlementContainer.querySelectorAll('.ptc-card');
      expect(ptcCards.length).toBe(2);

      // JS code blocks present inside `.ptc-code`!
      const codeHtml = Array.from(
        replay.postSettlementContainer.querySelectorAll('.ptc-code'),
      )
        .map((el) => el.textContent ?? '')
        .join('\n');
      expect(codeHtml).toContain('Promise.all');
      expect(codeHtml).toContain('tools.observe');

      // Child tool rows linked with `.ptool-parent-child[data-parent-tool-call-id]`!
      const parallelChildren = replay.postSettlementContainer.querySelectorAll(
        '.conversation-block--tool.ptool-parent-child[data-parent-tool-call-id="call-ptc-parallel"]',
      );
      expect(parallelChildren.length).toBe(2);
      const observeChildren = replay.postSettlementContainer.querySelectorAll(
        '.conversation-block--tool.ptool-parent-child[data-parent-tool-call-id="call-ptc-observe"]',
      );
      expect(observeChildren.length).toBe(1);

      // Observation handoff banner (`needs_model`) rendered cleanly!
      const needsModelCard = replay.postSettlementContainer.querySelector('.ptc-card.ptc-needs-model');
      expect(needsModelCard).not.toBeNull();
      expect(needsModelCard!.querySelector('.ptc-observation')?.textContent ?? '').toContain(
        'need user choice',
      );
      expect(needsModelCard!.textContent ?? '').toContain('candidate');

      // Grouped layout counts 2 programs + 3 children = 5 (NEVER duplicating outer `execute` rows)!
      const settledVmTurn = selectConversationViewModel(replay.liveState).mainLane.turns.find(
        (item) => item.turnId === goldenFixture.scenarios.execute_js_ptc_program.turnId,
      )!;
      const layout = groupedTurnLayout(settledVmTurn);
      expect(layout?.panel?.toolCount).toBe(5);
      expect(layout?.panel?.errorCount).toBe(0);
      expect(selectRoundOutline(settledVmTurn).length).toBe(2);
      // Programs are in separate model rounds (llmRound 0 and 1), so selectProgramBatches is 0.
      expect(selectProgramBatches(settledVmTurn)).toEqual([]);

      // Live ticks transitioned through `.ptc-running` while executing!
      expect(replay.runningTicks.some((tick) => tick.html.includes('ptc-running'))).toBe(true);

      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
    }
  });

  it('Scenario 3 (direct_readonly_and_search_tools): active spinners live (never Failed/no results/err chip); search_tools catalog cards & web_fetch settled', () => {
    const replay = replayGoldenScenario('direct_readonly_and_search_tools');
    try {
      expect(replay.runningTicks.length).toBeGreaterThanOrEqual(3);

      // At least one live tick shows active tool spinners while running!
      const spinnerTicks = replay.runningTicks.filter((tick) => tick.activeSpinners > 0);
      expect(spinnerTicks.length).toBeGreaterThan(0);

      // NEVER red Failed, NEVER "no results" warning, NEVER `.ptool-line-status--err`, NEVER fallback cards while streaming!
      for (const tick of replay.runningTicks) {
        expect(tick.hasFailedBadge, `unexpected failed badge at live syncSeq=${tick.syncSeq}`).toBe(false);
        expect(tick.hasErrChip, `unexpected err chip at live syncSeq=${tick.syncSeq}`).toBe(false);
        expect(tick.hasNoResultsWarning, `unexpected "no results" warning at live syncSeq=${tick.syncSeq}`).toBe(false);
        expect(tick.hasFallbackToolCard, `unexpected fallback card at live syncSeq=${tick.syncSeq}`).toBe(false);
      }

      assertLiveAndFreshDomMatch(replay);
      expandClosedToolPanels(replay.postSettlementContainer);
      expandClosedToolPanels(replay.freshSnapshotContainer);

      // Settled state shows all 4 direct ReadOnly tools, search_tools catalog cards, and web_fetch!
      const settledHtml = replay.postSettlementContainer.innerHTML;
      const settledText = replay.postSettlementContainer.textContent ?? '';
      expect(settledText).toContain('readme.md');
      expect(settledText).toContain('DIRECT_TOKEN');
      // search_tools renders real catalog match cards (`.ptool-tool-search-card`)!
      const catalogCards = replay.postSettlementContainer.querySelectorAll('.ptool-tool-search-card');
      expect(catalogCards.length).toBeGreaterThan(0);
      expect(replay.postSettlementContainer.querySelector('.ptool-tool-search-block')).not.toBeNull();
      // web_fetch renders its fetched URL/domain cleanly with SVG icon
      expect(settledText).toContain('127.0.0.1:41999/golden-spec');
      expect(settledHtml).toContain('<svg');
      expect(replay.postSettlementContainer.querySelectorAll('.ptool-line-status--err').length).toBe(0);

      const settledVmTurn = selectConversationViewModel(replay.liveState).mainLane.turns.find(
        (item) => item.turnId === goldenFixture.scenarios.direct_readonly_and_search_tools.turnId,
      )!;
      const layout = groupedTurnLayout(settledVmTurn);
      expect(layout?.panel?.toolCount).toBe(4);
      expect(layout?.panel?.errorCount).toBe(0);

      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
    }
  });

  it('Scenario 4 (direct_mutating_command_and_edit): live running command card (never Failed); settled exitCode, output, write cards, and fileChanges', () => {
    const replay = replayGoldenScenario('direct_mutating_command_and_edit');
    try {
      expect(replay.runningTicks.length).toBeGreaterThanOrEqual(4);

      // Live ticks show running command card (`.ptool-cmd-running`), NEVER red Failed, NEVER fallback!
      const runningCmdTick = replay.runningTicks.find((tick) =>
        tick.html.includes('ptool-cmd-running'),
      );
      expect(runningCmdTick).toBeDefined();
      for (const tick of replay.runningTicks) {
        expect(tick.hasFailedBadge, `unexpected failed badge at live syncSeq=${tick.syncSeq}`).toBe(false);
        expect(tick.hasErrChip, `unexpected err chip at live syncSeq=${tick.syncSeq}`).toBe(false);
        expect(tick.hasFallbackToolCard, `unexpected fallback card at live syncSeq=${tick.syncSeq}`).toBe(false);
      }

      assertLiveAndFreshDomMatch(replay);
      expandClosedToolPanels(replay.postSettlementContainer);
      expandClosedToolPanels(replay.freshSnapshotContainer);

      // Settled DOM shows command output (`hello-golden`), exit code 0 / ok state, write cards & fileChanges!
      const settledText = replay.postSettlementContainer.textContent ?? '';
      expect(settledText).toContain('echo hello-golden');
      expect(settledText).toContain('hello-golden');
      expect(
        replay.postSettlementContainer.querySelector('.ptool-cmd-ok, .ptool-cmd-block'),
      ).not.toBeNull();
      expect(settledText).toContain('config.txt');
      expect(settledText).toContain('artifact.txt');

      // Real `file-changes` receipt block rendered with both changed files!
      const fileChangesBlock = replay.postSettlementContainer.querySelector(
        '.conversation-block--file-changes',
      );
      expect(fileChangesBlock).not.toBeNull();
      const fcFiles = Array.from(fileChangesBlock!.querySelectorAll('.fc-path')).map((el) =>
        (el.textContent ?? '').trim(),
      );
      expect(fcFiles).toContain('config.txt');
      expect(fcFiles).toContain('artifact.txt');

      const settledVmTurn = selectConversationViewModel(replay.liveState).mainLane.turns.find(
        (item) => item.turnId === goldenFixture.scenarios.direct_mutating_command_and_edit.turnId,
      )!;
      const layout = groupedTurnLayout(settledVmTurn);
      expect(layout?.panel?.toolCount).toBe(3);
      expect(layout?.panel?.errorCount).toBe(0);

      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
    }
  });

  it('Scenario 5 (multi_round_narration_and_storage_parity): DOM order keeps R1 thinking/narration/tool BEFORE R2 thinking/final answer across TofuDB & SQLite', () => {
    const scenario = goldenFixture.scenarios.multi_round_narration_and_storage_parity;
    const replay = replayGoldenScenario('multi_round_narration_and_storage_parity');
    const sqliteMount = createMountedSurface();
    try {
      // Strictly validate SQLite parity payloads too!
      const sqliteSnapshot = decodeConversationSyncSnapshot(scenario.sqliteSettledSnapshot);
      assertConversationSyncSchema<ConversationTurnRead>(
        'ConversationTurnRead',
        scenario.sqliteSettledTurnRead,
      );

      // Verify exact chronological block ordering in selectTurnBlocks for BOTH authorities!
      const tofudbTurn = replay.settledSnapshot.turns.find(
        (turn) => turn.turnId === scenario.turnId,
      )!;
      const sqliteTurn = sqliteSnapshot.turns.find(
        (turn) => turn.turnId === scenario.turnId,
      )!;
      const tofudbKinds = selectTurnBlocks(tofudbTurn).map((b) => `${b.kind}:${b.blockId}`);
      const sqliteKinds = selectTurnBlocks(sqliteTurn).map((b) => `${b.kind}:${b.blockId}`);
      expect(tofudbKinds).toEqual(sqliteKinds);

      // Verify DOM order in rendered surface:
      // R1 thinking -> R1 narration ("Checking workspace...") -> tool (status.txt)
      // BEFORE R2 final thinking ("R2 final thought") & final answer ("All checked.")!
      const checkChronologicalDom = (root: HTMLElement) => {
        const text = root.textContent ?? '';
        const idxR1Think = text.indexOf('R1 thinking');
        const idxR1Narr = text.indexOf('Checking workspace...');
        const idxTool = text.indexOf('status.txt');
        const idxR2Think = text.indexOf('R2 final thought');
        const idxFinal = text.indexOf('All checked.');
        expect(idxR1Think).toBeGreaterThanOrEqual(0);
        expect(idxR1Narr).toBeGreaterThanOrEqual(0);
        expect(idxTool).toBeGreaterThanOrEqual(0);
        expect(idxR2Think).toBeGreaterThanOrEqual(0);
        expect(idxFinal).toBeGreaterThanOrEqual(0);
        // R1 thinking precedes R2 thinking (even when grouped into a single thinking disclosure!)
        expect(idxR1Think).toBeLessThan(idxR2Think);
        // R1 narration & tool precede the final deliverable answer!
        expect(idxR1Narr).toBeLessThan(idxFinal);
        expect(idxTool).toBeLessThan(idxFinal);
        expect(idxR2Think).toBeLessThan(idxFinal);
      };

      checkChronologicalDom(replay.postSettlementContainer);
      checkChronologicalDom(replay.freshSnapshotContainer);

      // Hydrate SQLite snapshot into its own DOM surface and assert identical DOM output!
      const sqliteStore = createTurnStore(scenario.conversationId);
      sqliteStore.dispatch({
        type: 'snapshot',
        snapshot: { ...sqliteSnapshot, authoritativeFull: true } as unknown as TurnSnapshotInput,
      });
      sqliteMount.surface.render(selectConversationViewModel(sqliteStore.getState()));
      checkChronologicalDom(sqliteMount.container);
      expect(sqliteMount.container.innerHTML).toBe(replay.freshSnapshotHtml);

      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
      sqliteMount.surface.dispose();
      sqliteMount.container.remove();
    }
  });

  it('Scenario 6 (schema_rejection_and_legacy_initiator): rejected badge/reason renders cleanly and folded origin passes strict contract validation', () => {
    const scenario = goldenFixture.scenarios.schema_rejection_and_legacy_initiator;
    const replay = replayGoldenScenario('schema_rejection_and_legacy_initiator');
    try {
      // Strictly validate legacy input turn read & SSE upsert frames with folded `origin`!
      const legacyTurnRead = assertConversationSyncSchema<ConversationTurnRead>(
        'ConversationTurnRead',
        scenario.legacyInputTurnRead,
      );
      expect(legacyTurnRead.turn.projection).not.toHaveProperty('initiator');
      expect(legacyTurnRead.turn.projection.origin).toEqual({
        blockId: 'origin',
        initiator: 'operator',
        sourceConversationId: 'conv-legacy-root',
      });

      expect(scenario.legacyUpsertSseEvents?.length ?? 0).toBeGreaterThan(0);
      for (const frame of scenario.legacyUpsertSseEvents ?? []) {
        const ev = decodeConversationSyncEvent(frame.data);
        if (ev.type === 'turn.upsert') {
          const turns = ((ev.payload as Record<string, unknown>).turns ?? []) as TurnRecord[];
          for (const turn of turns) {
            expect(turn.projection).not.toHaveProperty('initiator');
          }
        }
      }

      assertLiveAndFreshDomMatch(replay);
      expandClosedToolPanels(replay.postSettlementContainer);
      expandClosedToolPanels(replay.freshSnapshotContainer);

      // Verify rejected tool call rendered `.ptool-rejected` + badge + reason cleanly!
      const rejectedLine = replay.postSettlementContainer.querySelector('.ptool-rejected');
      expect(rejectedLine).not.toBeNull();
      expect(rejectedLine!.querySelector('.ptool-badge-reject')).not.toBeNull();
      const reasonText = rejectedLine!.querySelector('.ptool-error-reason')?.textContent ?? '';
      expect(reasonText).toContain('missing required parameter');
      expect(reasonText).toContain('schema_validation');

      // Recovery read_file call + final answer also rendered cleanly!
      const settledText = replay.postSettlementContainer.textContent ?? '';
      expect(settledText).toContain('valid.txt');
      expect(settledText).toContain('Schema rejection handled cleanly and valid.txt was read.');

      const settledVmTurn = selectConversationViewModel(replay.liveState).mainLane.turns.find(
        (item) => item.turnId === goldenFixture.scenarios.schema_rejection_and_legacy_initiator.turnId,
      )!;
      const layout = groupedTurnLayout(settledVmTurn);
      expect(layout?.panel?.toolCount).toBe(2);
      expect(layout?.panel?.errorCount).toBe(1);

      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
    }
  });

  it('Scenario 7 (telemetry_usage_cost_and_interrupted_accounting): real Rust usage/cost/timingTrace/lastRoundUsage render token & cost tags live, on reload, and on mid-stream user abort', () => {
    const scenario = goldenFixture.scenarios.telemetry_usage_cost_and_interrupted_accounting;
    expect(scenario).toBeDefined();
    const replay = replayGoldenScenario('telemetry_usage_cost_and_interrupted_accounting');
    try {
      // Strictly validate interruptedSnapshot against conversation-sync.generated.ts schema too!
      const interruptedSnap = decodeConversationSyncSnapshot(scenario.interruptedSnapshot);
      const settledTurn = replay.settledSnapshot.turns.find((tr) => tr.turnId === scenario.turnId)!;
      const liveTurn = replay.liveState.turnsById[scenario.turnId]!;
      const interruptedTurn = interruptedSnap.turns.find((tr) => tr.actor === 'assistant')!;

      // Live SSE replay and fresh reload produce identical telemetry projection!
      expect(liveTurn.projection.model).toBe('claude-opus-4-6');
      expect(settledTurn.projection.model).toBe('claude-opus-4-6');
      expect(settledTurn.projection.providerId).toBe('anthropic-direct');
      expect(settledTurn.projection.thinkingDepth).toBe('high');
      expect(settledTurn.projection.timingTrace?.clockSource).toBe('server-monotonic');
      expect(settledTurn.projection.timingTrace?.coverage).toBe('full');
      expect(settledTurn.projection.timingTrace?.running).toBe(false);
      expect(settledTurn.projection.lastRoundUsage?.tokensIn).toBe(10_100);
      expect(settledTurn.projection.apiRounds?.length).toBe(2);

      // Token normalizer parses real Rust projection cleanly!
      const norm = normalizeTokenUsage(settledTurn.projection.usage);
      expect(norm.totalInputTokens).toBe(19_800);
      expect(norm.cacheReadTokens).toBe(17_700);
      expect(norm.cacheWriteTokens).toBe(500);
      expect(norm.outputTokens).toBe(570);
      expect(norm.thinkingTokens).toBe(290);

      // Server-monotonic timing presenter extracts valid durationMs (proves TofuDB preserved clockSource!).
      const timing = presentTurnExecutionTiming(
        settledTurn.projection.timingTrace,
        settledTurn.updatedAt,
        settledTurn.projection.timingTrace?.taskId,
      );
      expect(timing.durationMs).not.toBeNull();
      expect(timing.settledAtMs).toBeGreaterThan(0);

      // Load REAL finish_info.js + cost.js + context-bar.js into node:vm and render REAL Rust projections!
      const costSource = readFileSync(
        join(repoRoot, 'frontend/src/runtime/sections/core/cost.js'),
        'utf8',
      );
      const finishInfoSource = readFileSync(
        join(repoRoot, 'frontend/src/runtime/sections/ui/finish_info.js'),
        'utf8',
      );
      const contextBarSource = readFileSync(
        join(repoRoot, 'frontend/src/runtime/sections/context-bar.js'),
        'utf8',
      );
      const promptTokensStart = contextBarSource.indexOf('function _promptTokensFromUsage(');
      const promptTokensEnd = contextBarSource.indexOf('\n  }\n', promptTokensStart);
      const promptTokensSnippet = contextBarSource.slice(promptTokensStart, promptTokensEnd + 4);

      const enLocale = JSON.parse(
        readFileSync(join(repoRoot, 'frontend/src/i18n/locales/en.json'), 'utf8'),
      ) as Record<string, string>;
      const tWithLocale = (key: string, vars?: Record<string, unknown>): string => {
        let out = enLocale[key] ?? key;
        if (vars) {
          for (const [k, v] of Object.entries(vars)) {
            out = out.replaceAll(`{${k}}`, String(v));
          }
        }
        return out;
      };
      const telemetrySandbox: Record<string, unknown> = {
        console,
        Date,
        Math,
        JSON,
        Object,
        Array,
        Map,
        Set,
        WeakMap,
        Number,
        String,
        Boolean,
        RegExp,
        Error,
        Promise,
        setTimeout: () => 0,
        clearTimeout: () => {},
        localStorage: { getItem: () => null, setItem: () => {} },
        document: { getElementById: () => null, querySelectorAll: () => [] },
        window: undefined,
        runtimeScope: Object.create(null),
        config: { model: 'claude-opus-4-6', defaultThinkingDepth: 'medium', thinkingDepth: 'high' },
        serverModel: 'claude-opus-4-6',
        _safeJsonParse: (s: string | null, fb: unknown) => {
          try { return s ? JSON.parse(s) : fb; } catch { return fb; }
        },
        t: tWithLocale,
        Icon: iconHtml,
        escapeHtml,
        normalizeTokenUsage,
        presentTurnExecutionTiming,
        _formatTurnDuration: (ms: number) => `${(ms / 1000).toFixed(1)}s`,
        modelDisplayLabel: (m: string) => m,
        formatModelName: (m: string) => m,
        getModelLabel: (m: string) => m,
      };
      telemetrySandbox.window = telemetrySandbox;
      vm.createContext(telemetrySandbox);
      vm.runInContext(costSource, telemetrySandbox);
      vm.runInContext(finishInfoSource, telemetrySandbox);
      vm.runInContext(promptTokensSnippet, telemetrySandbox);
      const renderFinishInfo = telemetrySandbox.renderFinishInfo as (msg: Record<string, unknown>) => string;
      const promptTokensFromUsage = telemetrySandbox._promptTokensFromUsage as (u: unknown) => number;

      // Context meter reads exact prompt tokens from Rust lastRoundUsage (step 1b), apiRounds[-1].usage (step 2), and aggregate usage (step 3).
      expect(settledTurn.projection.lastRoundUsage?.tokensIn).toBe(10_100);
      expect(promptTokensFromUsage(settledTurn.projection.apiRounds?.[1]?.usage)).toBe(10_100);
      expect(promptTokensFromUsage(settledTurn.projection.usage)).toBe(19_800);

      // 7a: Settled normal conversation renders token pill, CNY cost pill, cache savings, and server timing!
      const completedHtml = renderFinishInfo({
        ...settledTurn.projection,
        _turnStatus: settledTurn.status,
        _turnUpdatedAt: settledTurn.updatedAt,
        _taskId: settledTurn.projection.timingTrace?.taskId,
        _turnSettlement: settledTurn.settlement,
      });
      expect(completedHtml).toContain('class="token-tag"');
      expect(completedHtml).toContain('19.8k');
      expect(completedHtml).toContain('17.7k');
      expect(completedHtml).toContain('1.6k');
      expect(completedHtml).toContain('570');
      expect(completedHtml).toContain('290');
      expect(completedHtml).toContain('cost-savings');
      expect(completedHtml).toContain('cost-tag');
      expect(completedHtml).toContain('¥');
      expect(completedHtml).not.toContain('NaN');
      expect(completedHtml).not.toContain('undefined');
      expect(completedHtml).toContain('finish-tag timing');

      // 7b: Interrupted thinking stream (reproducing mxmguofz97n7r4) renders estimated token pill (~) & cost!
      expect(interruptedTurn.status).toBe('interrupted');
      expect(interruptedTurn.projection.usageComplete).toBe(false);
      const interruptedHtml = renderFinishInfo({
        ...interruptedTurn.projection,
        _turnStatus: interruptedTurn.status,
        _turnUpdatedAt: interruptedTurn.updatedAt,
        _taskId: interruptedTurn.projection.timingTrace?.taskId,
        _turnSettlement: interruptedTurn.settlement,
      });
      expect(interruptedHtml).toContain('class="token-tag"');
      expect(interruptedHtml).toContain('~');
      expect(interruptedHtml).toContain('cost-tag');
      expect(interruptedHtml).toContain('¥');
      expect(interruptedHtml).not.toContain('NaN');
      expect(interruptedHtml).not.toContain('undefined');

      // 7c: Historical camelCase-only Rust turn without settled `cost` STILL renders token pill cleanly!
      const historicalHtml = renderFinishInfo({
        usage: {
          rounds: 1,
          inputTokens: 4200,
          outputTokens: 350,
          totalTokens: 4550,
          cacheReadTokens: 1000,
          cacheWriteTokens: 0,
          thinkingTokens: 120,
          estimatedCostUsd: 0.025,
        },
        _conversationModel: 'claude-opus-4-6',
        _turnStatus: 'completed',
        _turnUpdatedAt: 1_700_000_000_000,
      });
      expect(historicalHtml).toContain('class="token-tag"');
      expect(historicalHtml).toContain('4.2k');
      expect(historicalHtml).toContain('350');
      expect(historicalHtml).not.toContain('NaN');

      assertLiveAndFreshDomMatch(replay);
    } finally {
      replay.cleanup();
    }
  });

  it('real runtime renders explicit missing details for ACP live/history rounds without fabricating a $ prompt', () => {
    const renderRound = (round: Record<string, unknown>, status: 'running' | 'completed'): string => {
      const turn = {
        turnId: 'turn-missing-details',
        status,
        attemptId: 'attempt-missing-details',
        taskId: 'task-missing-details',
        source: {
          conversationId: 'conversation-missing-details',
          projection: { toolRounds: [round] },
          settlement: {},
        },
      };
      const block = {
        kind: 'tool',
        blockId: round.toolCallId,
        toolCallId: round.toolCallId,
        name: round.toolName,
        input: undefined,
        result: undefined,
        round,
      };
      return realToolRuntime.renderToolBlockHtml(block as never, turn as never);
    };
    const missingDetails = t('tool.detailsUnavailable');
    const missingCommand = t('toolCommandExecution.commandUnavailable');

    // ACP external runtime: history and live rounds carry only a prompt-only
    // title (`$`) and no structured arguments. The row must say so plainly and
    // keep any recorded output.
    for (const status of ['running', 'completed'] as const) {
      const acpRound = {
        toolName: 'external_tool',
        toolCallId: `ext-${status}`,
        status: status === 'running' ? 'searching' : 'done',
        query: '$',
        roundNum: 1,
        llmRound: 0,
        ...(status === 'completed'
          ? { toolContent: 'recorded ACP output', results: [{}] }
          : {}),
      };
      const html = renderRound(acpRound, status);
      expect(html).toContain(missingDetails);
      expect(html).not.toMatch(/<span class="ptool-text">\$\s*<\/span>/);
      if (status === 'completed') expect(html).toContain('recorded ACP output');
    }

    // Native command paths keep real recorded evidence across live and history.
    const nativeLive = renderRound({
      toolName: 'run_command',
      toolCallId: 'native-live',
      status: 'searching',
      query: '$ echo live',
      toolArgs: '{"command":"echo live"}',
      roundNum: 1,
      llmRound: 0,
    }, 'running');
    expect(nativeLive).toContain('$ echo live');
    expect(nativeLive).not.toContain(missingCommand);

    const nativeHistory = renderRound({
      toolName: 'run_command',
      toolCallId: 'native-history',
      status: 'done',
      query: '$ echo history',
      toolArgs: '{"command":"echo history"}',
      toolContent: 'history\n[exit code: 0]',
      results: [{ exitCode: 0, output: 'history' }],
      roundNum: 2,
      llmRound: 1,
    }, 'completed');
    expect(nativeHistory).toContain('$ echo history');
    expect(nativeHistory).not.toContain(missingCommand);

    // ACP MCP-bridge command rounds carry a serialized ARGUMENT preview only.
    const acpBridgeHistory = renderRound({
      toolName: 'run_command',
      toolCallId: 'tofu-mcp-1',
      status: 'done',
      query: '{"command":"ls -la"}',
      toolContent: 'bridge output\n[exit code: 0]',
      results: [{ exitCode: 0, output: 'bridge output' }],
      roundNum: 3,
      llmRound: 2,
    }, 'completed');
    expect(acpBridgeHistory).toContain(missingCommand);
    expect(acpBridgeHistory).toContain('bridge output');
    expect(acpBridgeHistory).not.toContain('&quot;command&quot;');
    expect(acpBridgeHistory).not.toContain('$ {');

    const missingNative = renderRound({
      toolName: 'run_command',
      toolCallId: 'native-missing',
      status: 'done',
      query: '$',
      toolContent: 'still recorded output\n[exit code: 0]',
      results: [{ exitCode: 0, output: 'still recorded output' }],
      roundNum: 4,
      llmRound: 3,
    }, 'completed');
    expect(missingNative).toContain(missingCommand);
    expect(missingNative).toContain('still recorded output');
    expect(missingNative).not.toMatch(/<code>\$\s*<\/code>/);
  });
});
