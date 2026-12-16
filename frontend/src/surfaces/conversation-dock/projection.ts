/**
 * Pure projection for the Conversation Context & Execution Dock.
 *
 * Responsibility: unify authoritative Turn projections, context watermark,
 * background agents/commands, studio deliverables, published artifacts,
 * workspace roots/branches, and evidence citations into one calm view model.
 * Zero DOM access, zero network calls, zero timers.
 */
import type { AgentDockItem } from '../../agent-sidebar-dock';
import { swarmAgentBrief } from '../../conversation/presentation/swarm-launch-summary';
import type {
  TurnContextChecklist,
  TurnContextRoot,
  TurnContextTool,
} from '../../conversation/ui/turn-context-rail/contracts';
import {
  normalizeTurnContextChecklist,
  normalizeTurnContextGit,
  projectTurnContextRail,
  turnContextRootBranch,
} from '../../conversation/ui/turn-context-rail/projection';
import { normalizeTokenUsage } from '../../token-usage';
import type {
  ConversationDockModel,
  DockAgentEntry,
  DockAssetFilter,
  DockCitationItem,
  DockCommandEntry,
  DockDeliverableItem,
  DockDeliverableKind,
  DockTelemetryModel,
} from './types';

type Rec = Record<string, unknown>;

export interface DockContextMeterInput {
  readonly used?: number;
  readonly limit?: number | null;
  readonly known?: boolean;
  readonly pct?: number | null;
  readonly zone?: string;
  readonly compactions?: number | null;
  readonly hasHistory?: boolean;
  readonly compacting?: boolean;
  readonly compactionScheduled?: boolean;
}

export interface DockCinemaArtifactInput {
  readonly name?: string;
  readonly path?: string;
  readonly kind?: string;
  readonly size_bytes?: number;
  readonly editable?: boolean;
  readonly slide_count?: number;
  readonly theme_preset?: string;
  readonly subtitle_vtt?: string;
  readonly can_redub?: boolean;
}

export interface DockCinemaSnapshotInput {
  readonly conv_id?: string;
  readonly spend?: { readonly total_usd?: number };
  readonly slides?: readonly DockCinemaArtifactInput[];
  readonly audio?: readonly DockCinemaArtifactInput[];
  readonly documents?: readonly DockCinemaArtifactInput[];
  readonly artifacts?: readonly DockCinemaArtifactInput[];
  readonly latest_video?: string | null;
  readonly latest_video_vtt?: string | null;
}

export interface DockPublishedArtifactInput {
  readonly id?: string;
  readonly title?: string;
  readonly format?: string;
  readonly source_ref?: { readonly path?: string };
  readonly version?: number;
  readonly created_at?: number;
}

export interface DockBackgroundCommandInput {
  readonly command_id?: string;
  readonly command?: string;
  readonly status?: string;
  readonly elapsed_s?: number;
}

export interface DockProjectStateInput {
  readonly active?: boolean;
  readonly path?: string;
  readonly readOnly?: boolean;
  readonly fileCount?: number;
  readonly gitBranch?: string;
  readonly gitBranches?: readonly { readonly path?: string; readonly branch?: string }[];
  readonly extraRoots?: readonly (string | { readonly path?: string; readonly readOnly?: boolean })[];
}

export interface DockProjectionInput {
  readonly convId: string;
  readonly convTitle: string;
  readonly turns: readonly Rec[];
  readonly isStreaming?: boolean;
  readonly liveComposerContext?: Rec | null;
  readonly liveTodos?: readonly Rec[];
  readonly contextMeter?: DockContextMeterInput | null;
  readonly agents?: readonly AgentDockItem[];
  readonly commands?: readonly DockBackgroundCommandInput[];
  readonly cinemaSnapshot?: DockCinemaSnapshotInput | null;
  readonly cinemaFileUrl?: (convId: string, filePath: string) => string;
  readonly publishedArtifacts?: readonly DockPublishedArtifactInput[];
  readonly projectState?: DockProjectStateInput | null;
  readonly memoryEnabled?: boolean;
  readonly resourceSummary?: string;
  readonly resourceTone?: string;
  readonly hasProjectBrain?: boolean;
  readonly workingFactsCount?: number;
  readonly staleWorkingFactsCount?: number;
  readonly modelLabel?: (modelId: string) => string;
  readonly brandIconHtml?: (modelId: string) => string;
  readonly providerLabel?: (providerId: string) => string;
  readonly fallbackCost?: (usage: Rec, modelId: string, providerId: string) => Rec | null;
  readonly turnDurationMs?: (turn: Rec) => number | null;
  readonly turnServingRoute?: (projection: Rec) => { model?: string; providerId?: string };
  readonly turnReasoningDepth?: (projection: Rec) => string;
}

function asRec(value: unknown): Rec | null {
  return value && typeof value === 'object' && !Array.isArray(value) ? (value as Rec) : null;
}

function asStr(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function asNum(value: unknown): number | null {
  const n = Number(value);
  return Number.isFinite(n) ? n : null;
}

function basename(filePath: string): string {
  const parts = filePath.split(/[\\/]/).filter(Boolean);
  return parts.at(-1) || filePath;
}

function shortDir(filePath: string): string {
  const parts = filePath.split('/').filter(Boolean);
  if (parts.length <= 2) return filePath;
  return parts.slice(-2).join('/');
}

function parentPath(filePath: string): string {
  const idx = filePath.lastIndexOf('/');
  return idx > 0 ? filePath.slice(0, idx) : '';
}

function agentTone(status: string): DockAgentEntry['tone'] {
  if (['done', 'completed', 'succeeded'].includes(status)) return 'ok';
  if (['aborted', 'cancelled', 'canceled'].includes(status)) return 'cancelled';
  if (status === 'running') return 'live';
  if (status === 'pending') return 'queued';
  return ['failed', 'error'].includes(status) ? 'error' : 'attention';
}

function isArchivedAgent(status: string): boolean {
  return ['done', 'completed', 'succeeded', 'aborted', 'cancelled', 'canceled'].includes(status);
}

function extractTurnContextSnapshot(turn: Rec): Rec | null {
  const proj = asRec(turn.projection);
  if (!proj) return null;
  const cs = asRec(proj.contextSnapshot);
  if (cs) return asRec(cs.snapshot) ?? cs;
  return asRec(proj._ctx);
}

function extractLatestChecklist(turns: readonly Rec[], liveTodos?: readonly Rec[]): TurnContextChecklist | null {
  if (Array.isArray(liveTodos) && liveTodos.length > 0) {
    const normalized = normalizeTurnContextChecklist(liveTodos);
    if (normalized) return normalized;
  }
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const turn = turns[i];
    const proj = asRec(turn.projection);
    if (!proj) continue;
    const todoState = asRec(proj.todoState);
    if (todoState && Array.isArray(todoState.todos)) {
      const normalized = normalizeTurnContextChecklist(todoState.todos);
      if (normalized) return normalized;
    }
    if (Array.isArray(proj.todoState)) {
      const normalized = normalizeTurnContextChecklist(proj.todoState);
      if (normalized) return normalized;
    }
    if (Array.isArray(proj.todos)) {
      const normalized = normalizeTurnContextChecklist(proj.todos);
      if (normalized) return normalized;
    }
    const rounds = Array.isArray(proj.toolRounds) ? proj.toolRounds : [];
    for (let j = rounds.length - 1; j >= 0; j -= 1) {
      const round = asRec(rounds[j]);
      if (!round) continue;
      if (Array.isArray(round.todos)) {
        const normalized = normalizeTurnContextChecklist(round.todos);
        if (normalized) return normalized;
      }
      const results = Array.isArray(round.results) ? round.results : [];
      const firstResult = asRec(results[0]);
      if (firstResult && Array.isArray(firstResult.todos)) {
        const normalized = normalizeTurnContextChecklist(firstResult.todos);
        if (normalized) return normalized;
      }
    }
    const snap = extractTurnContextSnapshot(turn);
    if (snap && Array.isArray(snap.todos)) {
      const normalized = normalizeTurnContextChecklist(snap.todos);
      if (normalized) return normalized;
    }
  }
  return null;
}

function collectRoots(
  projectState: DockProjectStateInput | null | undefined,
  railRoots: readonly TurnContextRoot[],
): TurnContextRoot[] {
  if (projectState?.active && asStr(projectState.path)) {
    const git = normalizeTurnContextGit({
      branch: projectState.gitBranch || projectState.gitBranches?.[0]?.branch || '',
      branches: projectState.gitBranches || [],
    });
    const out: TurnContextRoot[] = [];
    const seen = new Set<string>();
    const addRoot = (rawPath: string, readOnly: boolean) => {
      const p = rawPath.trim();
      if (!p || seen.has(p)) return;
      seen.add(p);
      out.push({
        path: p,
        short: shortDir(p),
        readOnly,
        branch: turnContextRootBranch(git, p, out.length === 0),
      });
    };
    addRoot(projectState.path!, Boolean(projectState.readOnly));
    for (const extra of projectState.extraRoots || []) {
      if (typeof extra === 'string') addRoot(extra, false);
      else if (extra && typeof extra.path === 'string') addRoot(extra.path, Boolean(extra.readOnly));
    }
    return out;
  }
  return [...railRoots];
}

function classifyStudioArtifact(art: DockCinemaArtifactInput): { kind: DockDeliverableKind; filterGroup: Exclude<DockAssetFilter, 'all'>; badge: string } {
  const rawKind = asStr(art.kind).toLowerCase();
  const pathStr = asStr(art.path || art.name).toLowerCase();
  if (rawKind === 'slides' || pathStr.endsWith('.pptx')) {
    return { kind: 'slides', filterGroup: 'slides', badge: 'PPTX' };
  }
  if (rawKind === 'video' || /\.(mp4|mov|webm|mkv)$/.test(pathStr)) {
    return { kind: 'video', filterGroup: 'media', badge: 'VIDEO' };
  }
  if (rawKind === 'audio' || /\.(mp3|wav|m4a|ogg|aac|flac)$/.test(pathStr)) {
    return { kind: 'audio', filterGroup: 'media', badge: 'AUDIO' };
  }
  if (pathStr.endsWith('.pdf')) {
    return { kind: 'pdf', filterGroup: 'docs', badge: 'PDF' };
  }
  if (rawKind === 'image' || /\.(png|jpe?g|webp|gif|svg)$/.test(pathStr)) {
    return { kind: 'image', filterGroup: 'media', badge: 'IMG' };
  }
  return { kind: 'artifact', filterGroup: 'docs', badge: (rawKind || 'DOC').toUpperCase() };
}

function extractDeliverables(
  convId: string,
  turns: readonly Rec[],
  cinemaSnapshot: DockCinemaSnapshotInput | null | undefined,
  cinemaFileUrl: ((convId: string, filePath: string) => string) | undefined,
  publishedArtifacts: readonly DockPublishedArtifactInput[] | undefined,
): { items: DockDeliverableItem[]; cinemaSpendUsd: number | null } {
  const items: DockDeliverableItem[] = [];
  const seenKeys = new Set<string>();

  // 1. Studio Deliverables (PPTX, Video, Audio, Documents, Images)
  if (cinemaSnapshot && (!cinemaSnapshot.conv_id || cinemaSnapshot.conv_id === convId)) {
    const rawStudio: DockCinemaArtifactInput[] = [];
    const seenPaths = new Set<string>();
    const pushStudio = (entry: DockCinemaArtifactInput | undefined) => {
      if (!entry) return;
      const p = asStr(entry.path || entry.name);
      if (!p || seenPaths.has(p)) return;
      seenPaths.add(p);
      rawStudio.push(entry);
    };
    for (const s of cinemaSnapshot.slides || []) pushStudio({ ...s, kind: s.kind || 'slides' });
    if (cinemaSnapshot.latest_video) {
      pushStudio({
        name: basename(cinemaSnapshot.latest_video),
        path: cinemaSnapshot.latest_video,
        kind: 'video',
        subtitle_vtt: cinemaSnapshot.latest_video_vtt || undefined,
      });
    }
    for (const a of cinemaSnapshot.audio || []) pushStudio({ ...a, kind: a.kind || 'audio' });
    for (const d of cinemaSnapshot.documents || []) pushStudio({ ...d, kind: d.kind || 'document' });
    for (const art of cinemaSnapshot.artifacts || []) pushStudio(art);

    for (const art of rawStudio) {
      const pathStr = asStr(art.path || art.name);
      const { kind, filterGroup, badge } = classifyStudioArtifact(art);
      const title = asStr(art.name) || basename(pathStr);
      const subtitleParts: string[] = [];
      if (kind === 'slides' && typeof art.slide_count === 'number' && art.slide_count > 0) {
        subtitleParts.push(`${art.slide_count} slides`);
      }
      if (art.theme_preset) subtitleParts.push(art.theme_preset);
      if (typeof art.size_bytes === 'number' && art.size_bytes > 0) {
        subtitleParts.push(formatBytes(art.size_bytes));
      }
      if (!subtitleParts.length && parentPath(pathStr)) subtitleParts.push(parentPath(pathStr));
      const fileUrl = convId && pathStr && cinemaFileUrl ? cinemaFileUrl(convId, pathStr) : undefined;
      const vttUrl = convId && art.subtitle_vtt && cinemaFileUrl
        ? cinemaFileUrl(convId, art.subtitle_vtt) : undefined;
      const key = `studio:${pathStr}`;
      seenKeys.add(key);
      seenKeys.add(`path:${pathStr}`);
      items.push({
        id: key,
        kind,
        filterGroup,
        title,
        subtitle: subtitleParts.join(' · '),
        badge,
        path: pathStr,
        fileUrl,
        vttUrl,
        editableSlides: kind === 'slides' && art.editable !== false,
        slideCount: typeof art.slide_count === 'number' ? art.slide_count : undefined,
      });
    }
  }

  // 2. Published Artifacts (Markdown / HTML / SVG / PDF / File exports)
  for (const meta of publishedArtifacts || []) {
    const id = asStr(meta.id);
    if (!id) continue;
    const srcPath = asStr(meta.source_ref?.path);
    if (srcPath && seenKeys.has(`path:${srcPath}`)) continue;
    const fmt = asStr(meta.format).toLowerCase() || 'doc';
    const ext = srcPath.split('.').pop()?.toLowerCase() || '';
    let kind: DockDeliverableKind = 'artifact';
    let filterGroup: Exclude<DockAssetFilter, 'all'> = 'docs';
    let badge = fmt === 'markdown' ? 'MD' : fmt.toUpperCase();
    if (ext === 'pptx') { kind = 'slides'; filterGroup = 'slides'; badge = 'PPTX'; }
    else if (ext === 'pdf' || fmt === 'pdf') { kind = 'pdf'; filterGroup = 'docs'; badge = 'PDF'; }
    else if (['mp4', 'mov', 'webm'].includes(ext)) { kind = 'video'; filterGroup = 'media'; badge = 'VIDEO'; }
    else if (['mp3', 'wav', 'm4a'].includes(ext)) { kind = 'audio'; filterGroup = 'media'; badge = 'AUDIO'; }
    else if (['svg', 'png', 'jpg', 'jpeg', 'webp'].includes(fmt) || ['png', 'jpg', 'jpeg', 'webp'].includes(ext)) {
      kind = 'image'; filterGroup = 'media'; badge = (ext || fmt).toUpperCase();
    } else if (fmt === 'file' && ext) {
      badge = ext.toUpperCase();
    }
    const title = asStr(meta.title) || (srcPath ? basename(srcPath) : id);
    const subtitle = [
      srcPath ? parentPath(srcPath) : '',
      typeof meta.version === 'number' && meta.version > 1 ? `v${meta.version}` : '',
    ].filter(Boolean).join(' · ');
    if (srcPath) seenKeys.add(`path:${srcPath}`);
    items.push({
      id: `artifact:${id}`,
      kind,
      filterGroup,
      title,
      subtitle,
      badge,
      path: srcPath || title,
      artifactId: id,
    });
  }

  // 3. Modified Workspace Files from Turn projections (latest per path)
  const fileChangeMap = new Map<string, DockDeliverableItem>();
  for (const turn of turns) {
    const turnId = asStr(turn.turnId);
    const proj = asRec(turn.projection);
    const changes = Array.isArray(proj?.fileChanges) ? proj.fileChanges : [];
    for (const rawChange of changes) {
      const ch = asRec(rawChange);
      if (!ch) continue;
      const filePath = asStr(ch.path || ch.file || ch.filePath);
      if (!filePath) continue;
      const action = asStr(ch.action || ch.kind || ch.status).toLowerCase();
      const changeKind: 'created' | 'modified' | 'deleted' =
        action.includes('create') || action === 'added' || action === 'new' ? 'created'
          : action.includes('delet') || action === 'removed' ? 'deleted'
            : 'modified';
      const additions = asNum(ch.additions ?? ch.linesAdded ?? ch.added);
      const deletions = asNum(ch.deletions ?? ch.linesRemoved ?? ch.removed);
      const badge = changeKind === 'created' ? 'A' : changeKind === 'deleted' ? 'D' : 'M';
      fileChangeMap.set(filePath, {
        id: `file:${filePath}`,
        kind: 'file-change',
        filterGroup: 'files',
        title: basename(filePath),
        subtitle: parentPath(filePath),
        badge,
        path: filePath,
        turnId,
        changeKind,
        additions,
        deletions,
      });
    }
  }
  for (const fc of fileChangeMap.values()) {
    items.push(fc);
  }

  const spendVal = asNum(cinemaSnapshot?.spend?.total_usd);
  return {
    items,
    cinemaSpendUsd: spendVal !== null && spendVal > 0 ? spendVal : null,
  };
}

function extractCitations(turns: readonly Rec[]): DockCitationItem[] {
  const out: DockCitationItem[] = [];
  const seen = new Set<string>();
  const add = (item: DockCitationItem) => {
    if (seen.has(item.id) || out.length >= 24) return;
    seen.add(item.id);
    out.push(item);
  };

  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const turn = turns[i];
    const turnId = asStr(turn.turnId);
    const proj = asRec(turn.projection);
    if (!proj) continue;

    // 1. Conversation references (`convRefs`)
    const refs = Array.isArray(proj.convRefs) ? proj.convRefs : [];
    for (const rawRef of refs) {
      const r = asRec(rawRef);
      if (!r) continue;
      const id = asStr(r.id || r.convId || r.conversationId);
      const title = asStr(r.title || r.label || id);
      if (!title) continue;
      add({
        id: `convref:${id || title}`,
        label: title,
        detail: id ? `#${id.slice(0, 8)}` : '',
        turnId,
        kind: 'conv-ref',
      });
    }

    // 2. Evidence ledger / supplied citations
    const ledger = asRec(proj.evidenceLedger);
    const sources = [
      ...(Array.isArray(proj.citations) ? proj.citations : []),
      ...(Array.isArray(ledger?.sources) ? ledger.sources : []),
      ...(Array.isArray(ledger?.citations) ? ledger.citations : []),
    ];
    for (const rawSrc of sources) {
      const s = asRec(rawSrc);
      if (!s) continue;
      const url = asStr(s.url || s.href);
      const label = asStr(s.title || s.label || s.name || s.source || url);
      if (!label) continue;
      let detail = asStr(s.domain || s.host || s.kind);
      if (!detail && url) {
        try { detail = new URL(url).hostname.replace(/^www\./, ''); } catch { /* ignore */ }
      }
      add({
        id: `cite:${url || label}`,
        label,
        detail,
        url: /^https?:\/\//i.test(url) ? url : undefined,
        turnId,
        kind: 'citation',
      });
    }

    // 3. Web search results in toolRounds (when no explicit evidence ledger filled the list)
    const rounds = Array.isArray(proj.toolRounds) ? proj.toolRounds : [];
    for (const rawRound of rounds) {
      const round = asRec(rawRound);
      if (!round) continue;
      const results = Array.isArray(round.results) ? round.results : [];
      for (const rawRes of results) {
        const res = asRec(rawRes);
        if (!res) continue;
        const url = asStr(res.url || res.link);
        if (!url || !/^https?:\/\//i.test(url)) continue;
        const label = asStr(res.title || res.name) || url;
        let detail = '';
        try { detail = new URL(url).hostname.replace(/^www\./, ''); } catch { /* ignore */ }
        add({
          id: `cite:${url}`,
          label,
          detail,
          url,
          turnId,
          kind: 'citation',
        });
      }
    }
  }
  return out;
}

const WORKING_FACT_TOOL_NAMES = new Set(['record_working_fact', 'read_working_facts']);

/**
 * Pure heuristic check for working-facts activity already present in turn projections
 * (used only when an authoritative server summary count has not been supplied yet).
 */
export function hasTurnWorkingFactsEvidence(turns: readonly Rec[]): boolean {
  for (const turn of turns) {
    const proj = asRec(turn.projection);
    if (!proj) continue;
    if (Array.isArray(proj.workingFacts) && proj.workingFacts.length > 0) return true;
    const segments = Array.isArray(proj.segments) ? proj.segments : [];
    for (const rawSeg of segments) {
      const seg = asRec(rawSeg);
      if (!seg) continue;
      if (asStr(seg.type) === 'system_note') {
        const reason = asStr(seg.reason) || asStr(asRec(seg.data)?.reason);
        if (reason === 'working_facts') return true;
      }
    }
    const rounds = Array.isArray(proj.toolRounds) ? proj.toolRounds : [];
    for (const rawRound of rounds) {
      const round = asRec(rawRound);
      if (!round) continue;
      const directTool = asStr(round.tool || round.name || round.toolName);
      if (WORKING_FACT_TOOL_NAMES.has(directTool)) return true;
      for (const listKey of ['calls', 'tools', 'results'] as const) {
        const entries = Array.isArray(round[listKey]) ? (round[listKey] as unknown[]) : [];
        for (const rawEntry of entries) {
          const entry = asRec(rawEntry);
          if (!entry) continue;
          const name = asStr(entry.name || entry.tool || entry.toolName);
          if (WORKING_FACT_TOOL_NAMES.has(name)) return true;
        }
      }
    }
  }
  return false;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function isSubscriptionProvider(providerId: string, subProvider: string): boolean {
  if (subProvider.trim().length > 0) return true;
  const pid = providerId.trim().toLowerCase();
  if (!pid) return false;
  if (pid.startsWith('oauth_') || pid.startsWith('local_cli:')) return true;
  return [
    'ark_coding_plan', 'bailian_coding_plan', 'bailian_token_plan',
    'baidu_token_plan', 'glm_coding_plan', 'tencent_coding_plan',
    'minimax_mplan', 'opencode_go', 'command_code', 'opendesign', 'kimi_code',
  ].includes(pid);
}

/** Pure projection from authoritative runtime snapshots into the Conversation Dock model. */
export function projectConversationDock(input: DockProjectionInput): ConversationDockModel {
  const turns = Array.isArray(input.turns) ? input.turns : [];
  const hasConversation = Boolean(input.convId && turns.length > 0);

  // Resolve latest per-turn context snapshot (or live composer context when none persisted).
  let latestContextSnap: Rec | null = null;
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const snap = extractTurnContextSnapshot(turns[i]);
    if (snap) { latestContextSnap = snap; break; }
  }
  const railModel = projectTurnContextRail(latestContextSnap ?? input.liveComposerContext ?? null, {
    modelLabel: input.modelLabel,
  });

  // Aggregate telemetry across assistant turns.
  let assistantTurns = 0;
  let latestModel = '';
  let latestProvider = '';
  let latestSubProvider = '';
  let latestAccountLabel = '';
  let latestDepth = '';
  let latestDurationMs: number | null = null;
  let isStreaming = Boolean(input.isStreaming);
  let hasUsage = false;
  let sumInput = 0;
  let hasInput = false;
  let sumTotalInput = 0;
  let hasTotalInput = false;
  let sumOutput = 0;
  let hasOutput = false;
  let sumCacheRead = 0;
  let hasCacheRead = false;
  let sumCacheWrite = 0;
  let hasCacheWrite = false;
  let sumThinking = 0;
  let hasThinking = false;
  let sumCostUsd = 0;
  let hasCostUsd = false;
  let sumCostCny = 0;
  let hasCostCny = false;
  let sumSubCostUsd = 0;
  let hasSubCostUsd = false;
  let sumSubCostCny = 0;
  let hasSubCostCny = false;
  let sumCashCostUsd = 0;
  let hasCashCostUsd = false;
  let sumCashCostCny = 0;
  let hasCashCostCny = false;
  let subCostTurns = 0;
  let cashCostTurns = 0;
  let sumCacheSavingsCny = 0;
  let hasCacheSavings = false;
  let hasCacheBreak = false;

  for (const turn of turns) {
    const actor = asStr(turn.actor);
    const status = asStr(turn.status);
    if (status === 'running' || status === 'pending') isStreaming = true;
    if (actor !== 'assistant' && actor !== 'planner') continue;
    assistantTurns += 1;
    const proj = asRec(turn.projection) || {};

    const route = input.turnServingRoute?.(proj);
    const model = asStr(route?.model || proj.model || proj.preset);
    const provider = asStr(route?.providerId || proj.providerId || proj.provider_id);
    if (model) latestModel = model;
    if (provider) latestProvider = provider;

    const depth = asStr(input.turnReasoningDepth?.(proj) || proj.thinkingDepth);
    if (depth) latestDepth = depth;

    const dur = input.turnDurationMs?.(turn) ?? asNum(proj.durationMs ?? proj.elapsedMs);
    if (dur !== null && dur > 0) latestDurationMs = dur;

    const usage = asRec(proj.usage);
    const settledCost = asRec(proj.cost);
    const costObj = settledCost || (usage && input.fallbackCost ? input.fallbackCost(usage, model, provider) : null);

    const apiRounds = Array.isArray(proj.apiRounds) ? proj.apiRounds : [];
    let turnSubProvider = asStr(asRec(usage?._dispatch)?.subscription_provider);
    let turnAccountLabel = asStr(asRec(usage?._dispatch)?.account_label || asRec(usage?._dispatch)?.account_id);
    for (const rawRound of apiRounds) {
      const roundObj = asRec(rawRound);
      if (!roundObj) continue;
      const rDisp = asRec(asRec(roundObj.usage)?._dispatch);
      const rSub = asStr(roundObj.subscriptionProvider || rDisp?.subscription_provider);
      const rAcct = asStr(rDisp?.account_label || roundObj.accountId || rDisp?.account_id);
      if (rSub) turnSubProvider = rSub;
      if (rAcct) turnAccountLabel = rAcct;
    }
    if (turnSubProvider) latestSubProvider = turnSubProvider;
    if (turnAccountLabel) latestAccountLabel = turnAccountLabel;
    const turnIsSubscription = isSubscriptionProvider(provider, turnSubProvider);

    if (usage || settledCost) {
      const tok = normalizeTokenUsage(usage, settledCost);
      if (tok.inputTokens !== null) { sumInput += tok.inputTokens; hasInput = true; hasUsage = true; }
      if (tok.totalInputTokens !== null) { sumTotalInput += tok.totalInputTokens; hasTotalInput = true; hasUsage = true; }
      if (tok.outputTokens !== null) { sumOutput += tok.outputTokens; hasOutput = true; hasUsage = true; }
      if (tok.cacheReadTokens !== null) { sumCacheRead += tok.cacheReadTokens; hasCacheRead = true; hasUsage = true; }
      if (tok.cacheWriteTokens !== null) { sumCacheWrite += tok.cacheWriteTokens; hasCacheWrite = true; hasUsage = true; }
      if (tok.thinkingTokens !== null) { sumThinking += tok.thinkingTokens; hasThinking = true; hasUsage = true; }
    }
    if (costObj) {
      const usd = asNum(costObj.costUsd ?? costObj.cost_usd);
      const cny = asNum(costObj.costCny ?? costObj.cost_cny);
      const savings = asNum(costObj.cacheSavingsCny ?? costObj.cache_savings_cny);
      if (usd !== null && usd > 0) {
        sumCostUsd += usd;
        hasCostUsd = true;
        if (turnIsSubscription) { sumSubCostUsd += usd; hasSubCostUsd = true; }
        else { sumCashCostUsd += usd; hasCashCostUsd = true; }
      }
      if (cny !== null && cny > 0) {
        sumCostCny += cny;
        hasCostCny = true;
        if (turnIsSubscription) { sumSubCostCny += cny; hasSubCostCny = true; }
        else { sumCashCostCny += cny; hasCashCostCny = true; }
      }
      if ((usd !== null && usd > 0) || (cny !== null && cny > 0)) {
        if (turnIsSubscription) subCostTurns += 1;
        else cashCostTurns += 1;
      }
      if (savings !== null && savings > 0) { sumCacheSavingsCny += savings; hasCacheSavings = true; }
    }
    if (apiRounds.some((r) => Boolean(asRec(r)?.cacheBreak))) {
      hasCacheBreak = true;
    }
  }

  const resolvedModelId = latestModel || railModel?.modelId || asStr(input.liveComposerContext?.model);
  const resolvedModelLabel = resolvedModelId
    ? (asStr(input.modelLabel?.(resolvedModelId)) || railModel?.modelLabel || resolvedModelId)
    : '';
  const resolvedDepth = latestDepth || railModel?.depth || asStr(input.liveComposerContext?.depth);
  const resolvedModes = railModel?.modes ?? [];
  const providerLabel = latestProvider
    ? (asStr(input.providerLabel?.(latestProvider)) || latestProvider)
    : '';

  const cacheHitPct = hasTotalInput && sumTotalInput > 0 && hasCacheRead
    ? Math.min(100, Math.round((sumCacheRead / sumTotalInput) * 100))
    : null;

  const meter = input.contextMeter;
  const rawZone = asStr(meter?.zone);
  const contextZone: DockTelemetryModel['contextZone'] =
    rawZone === 'ok' || rawZone === 'warn' || rawZone === 'hot' || rawZone === 'crit'
      ? rawZone : 'unknown';

  const telemetry: DockTelemetryModel = {
    modelId: resolvedModelId,
    modelLabel: resolvedModelLabel,
    brandIconHtml: resolvedModelId ? (input.brandIconHtml?.(resolvedModelId) ?? '') : '',
    depth: resolvedDepth,
    modes: resolvedModes,
    providerLabel,
    subscriptionProvider: latestSubProvider,
    accountLabel: latestAccountLabel.length > 18
      ? `${latestAccountLabel.slice(0, 8)}…${latestAccountLabel.slice(-6)}`
      : latestAccountLabel,
    turnCount: turns.length,
    assistantTurns,
    latestDurationMs,
    isStreaming,
    hasUsage,
    inputTokens: hasInput ? sumInput : null,
    totalInputTokens: hasTotalInput ? sumTotalInput : null,
    outputTokens: hasOutput ? sumOutput : null,
    cacheReadTokens: hasCacheRead ? sumCacheRead : null,
    cacheWriteTokens: hasCacheWrite ? sumCacheWrite : null,
    thinkingTokens: hasThinking ? sumThinking : null,
    cacheHitPct,
    hasCost: hasCostUsd || hasCostCny,
    costUsd: hasCostUsd ? sumCostUsd : null,
    costCny: hasCostCny ? sumCostCny : null,
    subscriptionCostUsd: hasSubCostUsd ? sumSubCostUsd : null,
    subscriptionCostCny: hasSubCostCny ? sumSubCostCny : null,
    apiCashCostUsd: hasCashCostUsd ? sumCashCostUsd : null,
    apiCashCostCny: hasCashCostCny ? sumCashCostCny : null,
    isSubscriptionOnly: subCostTurns > 0 && cashCostTurns === 0,
    cacheSavingsCny: hasCacheSavings ? sumCacheSavingsCny : null,
    hasCacheBreak,
    contextUsed: Math.max(0, Number(meter?.used) || 0),
    contextLimit: asNum(meter?.limit),
    contextKnown: Boolean(meter?.known),
    contextPct: asNum(meter?.pct),
    contextZone,
    compactionCount: asNum(meter?.compactions),
    hasCompactionHistory: Boolean(meter?.hasHistory) || (asNum(meter?.compactions) ?? 0) > 0,
    compacting: Boolean(meter?.compacting),
    compactionScheduled: Boolean(meter?.compactionScheduled),
  };

  // Execution: Checklist + Sub-Agents + Background Commands
  const checklist = extractLatestChecklist(turns, input.liveTodos);
  const activeAgents: DockAgentEntry[] = [];
  const finishedAgents: DockAgentEntry[] = [];
  for (const item of input.agents || []) {
    const status = asStr(item.status) || 'unknown';
    const archived = isArchivedAgent(status);
    const brief = swarmAgentBrief(item.objective);
    const entry: DockAgentEntry = {
      key: item.key,
      name: item.name,
      purpose: brief || item.name,
      status,
      statusLabel: item.statusLabel || status,
      tone: agentTone(status),
      roundCount: typeof item.roundCount === 'number' && item.roundCount > 0 ? item.roundCount : null,
      elapsedSeconds: null,
      archived,
      turnId: '',
      canOpenConversation: typeof item.openConversation === 'function',
      canStop: typeof item.stop === 'function',
      canInspect: typeof item.render === 'function',
    };
    if (archived) finishedAgents.push(entry);
    else activeAgents.push(entry);
  }

  const commands: DockCommandEntry[] = (input.commands || [])
    .filter((cmd) => Boolean(asStr(cmd.command)))
    .map((cmd, idx) => ({
      id: asStr(cmd.command_id) || `cmd-${idx}`,
      command: asStr(cmd.command),
      status: asStr(cmd.status) || 'running',
      elapsedSeconds: asNum(cmd.elapsed_s),
    }));

  const runningAgents = activeAgents.filter((a) => a.tone === 'live' || a.tone === 'queued').length;
  const runningCount = runningAgents + commands.length;
  const totalExecutionItems = (checklist ? checklist.total : 0) + activeAgents.length + finishedAgents.length + commands.length;

  // Deliverables & Workspace Assets
  const { items: deliverables, cinemaSpendUsd } = extractDeliverables(
    input.convId,
    turns,
    input.cinemaSnapshot,
    input.cinemaFileUrl,
    input.publishedArtifacts,
  );
  const counts: Record<DockAssetFilter, number> = {
    all: deliverables.length,
    slides: 0,
    media: 0,
    docs: 0,
    files: 0,
  };
  for (const item of deliverables) counts[item.filterGroup] += 1;

  // Context & Provenance
  const roots = collectRoots(input.projectState, railModel?.roots ?? []);
  const liveRail = input.liveComposerContext
    ? projectTurnContextRail(input.liveComposerContext, { modelLabel: input.modelLabel })
    : null;
  const tools: readonly TurnContextTool[] = (railModel?.tools.length ? railModel.tools : liveRail?.tools) ?? [];
  const citations = extractCitations(turns);
  const explicitFactsCount = asNum(input.workingFactsCount);
  const explicitStaleCount = asNum(input.staleWorkingFactsCount);
  const workingFactsCount = explicitFactsCount !== null
    ? Math.max(0, Math.floor(explicitFactsCount))
    : (hasTurnWorkingFactsEvidence(turns) ? 1 : 0);
  const staleWorkingFactsCount = explicitStaleCount !== null
    ? Math.max(0, Math.floor(explicitStaleCount))
    : 0;

  const hasLiveWork = isStreaming || runningCount > 0;
  const pendingTodos = checklist ? Math.max(0, checklist.total - checklist.done) : 0;
  const richMode = Boolean(
    checklist
    || activeAgents.length > 0
    || finishedAgents.length > 0
    || commands.length > 0
    || deliverables.length > 0
    || roots.length > 0
    || citations.length > 0,
  );
  const activityBadge = runningCount > 0
    ? runningCount
    : pendingTodos > 0
      ? pendingTodos
      : deliverables.length;

  return {
    convId: input.convId,
    convTitle: input.convTitle,
    hasConversation,
    richMode,
    activityBadge,
    hasLiveWork,
    telemetry,
    execution: {
      checklist,
      activeAgents,
      finishedAgents,
      commands,
      runningCount,
      totalCount: totalExecutionItems,
    },
    deliverables: {
      items: deliverables,
      counts,
      cinemaSpendUsd,
    },
    context: {
      projectActive: Boolean(input.projectState?.active || roots.length > 0),
      projectFileCount: Math.max(0, Number(input.projectState?.fileCount) || 0),
      roots,
      tools,
      memoryEnabled: Boolean(input.memoryEnabled),
      resourceSummary: asStr(input.resourceSummary),
      resourceTone: asStr(input.resourceTone) || 'idle',
      citations,
      hasProjectBrain: Boolean(input.hasProjectBrain),
      workingFactsCount,
      staleWorkingFactsCount,
    },
  };
}
