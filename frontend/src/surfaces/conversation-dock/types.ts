/**
 * Types for the Conversation Context & Execution Dock (`conversation-dock`).
 *
 * Responsibility: immutable projection contracts shared between the pure
 * projection builder (`projection.ts`), the declarative `lit-html` view
 * (`view.ts`), and the lazy shell controller (`index.ts`).
 */
import type {
  TurnContextChecklist,
  TurnContextRoot,
  TurnContextTool,
} from '../../conversation/ui/turn-context-rail/contracts';

export type DockSectionId = 'telemetry' | 'execution' | 'deliverables' | 'context';
export type DockAssetFilter = 'all' | 'slides' | 'media' | 'docs' | 'files';

export interface DockTelemetryModel {
  readonly modelId: string;
  readonly modelLabel: string;
  readonly brandIconHtml: string;
  readonly depth: string;
  readonly modes: readonly string[];
  readonly providerLabel: string;
  /** Canonical subscription pool identifier (`codex`, `claude`, `kimi`, ...) when served via subscription. */
  readonly subscriptionProvider?: string;
  /** Safe linked account identifier/alias (never secrets/tokens). */
  readonly accountLabel?: string;
  readonly turnCount: number;
  readonly assistantTurns: number;
  readonly latestDurationMs: number | null;
  readonly isStreaming: boolean;
  /** Aggregated token usage across the conversation; null values stay unknown (never fabricated). */
  readonly hasUsage: boolean;
  readonly inputTokens: number | null;
  readonly totalInputTokens: number | null;
  readonly outputTokens: number | null;
  readonly cacheReadTokens: number | null;
  readonly cacheWriteTokens: number | null;
  readonly thinkingTokens: number | null;
  readonly cacheHitPct: number | null;
  /** Aggregated cost across turns (USD and CNY from authoritative cost projections). */
  readonly hasCost: boolean;
  readonly costUsd: number | null;
  readonly costCny: number | null;
  /** Subscription-covered equivalent value vs direct API cash spend. */
  readonly subscriptionCostUsd?: number | null;
  readonly subscriptionCostCny?: number | null;
  readonly apiCashCostUsd?: number | null;
  readonly apiCashCostCny?: number | null;
  readonly isSubscriptionOnly?: boolean;
  readonly cacheSavingsCny: number | null;
  readonly hasCacheBreak: boolean;
  /** Context window occupancy mirrored from context-bar.js (`contextUsageSummary`). */
  readonly contextUsed: number;
  readonly contextLimit: number | null;
  readonly contextKnown: boolean;
  readonly contextPct: number | null;
  readonly contextZone: 'ok' | 'warn' | 'hot' | 'crit' | 'unknown';
  readonly compactionCount: number | null;
  readonly hasCompactionHistory: boolean;
  readonly compacting: boolean;
  readonly compactionScheduled: boolean;
}

export interface DockAgentEntry {
  readonly key: string;
  readonly name: string;
  readonly purpose: string;
  readonly status: string;
  readonly statusLabel: string;
  readonly tone: 'live' | 'queued' | 'ok' | 'cancelled' | 'error' | 'attention';
  readonly roundCount: number | null;
  readonly elapsedSeconds: number | null;
  readonly archived: boolean;
  readonly turnId: string;
  readonly canOpenConversation: boolean;
  readonly canStop: boolean;
  readonly canInspect: boolean;
}

export interface DockCommandEntry {
  readonly id: string;
  readonly command: string;
  readonly status: string;
  readonly elapsedSeconds: number | null;
}

export interface DockExecutionModel {
  readonly checklist: TurnContextChecklist | null;
  readonly activeAgents: readonly DockAgentEntry[];
  readonly finishedAgents: readonly DockAgentEntry[];
  readonly commands: readonly DockCommandEntry[];
  readonly runningCount: number;
  readonly totalCount: number;
}

export type DockDeliverableKind =
  | 'slides'
  | 'video'
  | 'audio'
  | 'pdf'
  | 'artifact'
  | 'image'
  | 'file-change';

export interface DockDeliverableItem {
  readonly id: string;
  readonly kind: DockDeliverableKind;
  readonly filterGroup: Exclude<DockAssetFilter, 'all'>;
  readonly title: string;
  readonly subtitle: string;
  readonly badge: string;
  readonly path: string;
  readonly artifactId?: string;
  readonly turnId?: string;
  readonly fileUrl?: string;
  readonly vttUrl?: string;
  readonly editableSlides?: boolean;
  readonly slideCount?: number;
  readonly changeKind?: 'created' | 'modified' | 'deleted';
  readonly additions?: number | null;
  readonly deletions?: number | null;
}

export interface DockDeliverablesModel {
  readonly items: readonly DockDeliverableItem[];
  readonly counts: Readonly<Record<DockAssetFilter, number>>;
  readonly cinemaSpendUsd: number | null;
}

export interface DockCitationItem {
  readonly id: string;
  readonly label: string;
  readonly detail: string;
  readonly url?: string;
  readonly turnId?: string;
  readonly kind: 'citation' | 'conv-ref' | 'memory';
}

export interface DockWorkingFactsSummary {
  readonly total: number;
  readonly stale: number;
}

export interface DockContextModel {
  readonly projectActive: boolean;
  readonly projectFileCount: number;
  readonly roots: readonly TurnContextRoot[];
  readonly tools: readonly TurnContextTool[];
  readonly memoryEnabled: boolean;
  readonly resourceSummary: string;
  readonly resourceTone: string;
  readonly citations: readonly DockCitationItem[];
  readonly hasProjectBrain: boolean;
  readonly workingFactsCount: number;
  readonly staleWorkingFactsCount: number;
}

export interface ConversationDockModel {
  readonly convId: string;
  readonly convTitle: string;
  readonly hasConversation: boolean;
  /** True when todos, agents, commands, deliverables, or project workspace elevate density. */
  readonly richMode: boolean;
  /** Compact badge count for the topbar toggle button. */
  readonly activityBadge: number;
  readonly hasLiveWork: boolean;
  readonly telemetry: DockTelemetryModel;
  readonly execution: DockExecutionModel;
  readonly deliverables: DockDeliverablesModel;
  readonly context: DockContextModel;
}

export interface ConversationDockViewState {
  readonly open: boolean;
  readonly widthPx: number;
  readonly dragging: boolean;
  readonly assetFilter: DockAssetFilter;
  readonly collapsedSections: Readonly<Record<DockSectionId, boolean>>;
  readonly showAllTodos: boolean;
  readonly showAllTools: boolean;
  readonly showFinishedAgents: boolean;
  readonly expandedAgentKey: string | null;
  readonly expandedAgentHtml: string;
  readonly expandedAgentLoading: boolean;
  readonly stoppingAgentKeys: ReadonlySet<string>;
}

export interface ConversationDockActions {
  close(): void;
  openInspector(): void;
  compactContext(): void;
  openCompactionHistory(): void;
  openWorkingFacts(): void;
  openProjectModal(): void;
  openProjectBrain(): void;
  openToolsPopover(anchor: HTMLElement): void;
  openMemoryModal(): void;
  openResources(): void;
  openArtifactsLibrary(): void;
  openArtifact(artifactId: string): void;
  openSlideStudio(deckPath: string, convId: string): void;
  openVideoTheater(item: DockDeliverableItem, convId: string): void;
  previewImage(item: DockDeliverableItem): void;
  scrollToTurn(turnId: string): void;
  openAgentConversation(agentKey: string): void;
  stopAgent(agentKey: string): void;
  toggleAgentDetail(agentKey: string): void;
  toggleSection(section: DockSectionId): void;
  setAssetFilter(filter: DockAssetFilter): void;
  toggleAllTodos(): void;
  toggleAllTools(): void;
  toggleFinishedAgents(): void;
  scrollToSection(section: DockSectionId): void;
  startResize(event: PointerEvent): void;
  stepResize(deltaPx: number): void;
  resetResize(): void;
}
