/**
 * Single canonical compaction presentation, localization, token-composition,
 * and snapshot-structuring authority (Principle 4).
 *
 * Shared by:
 * - Compaction History & Context Snapshot drawer (`compaction-viewer.js` via `compaction-viewer.ts`)
 * - Eager summary callers (`compaction-block.ts`, `context-meter.ts`,
 *   `turn-context-rail/markup.ts`) import the zero-import label/summary leaf
 *   `features/compaction-snapshot-summary.ts` directly so viewer-only helpers
 *   stay inside the demand-loaded compaction viewer chunk.
 *
 * Pure module: no DOM mutation except `jumpToCompactionSummary`, no globals,
 * no persistent caches, and zero raw English snake_case leaks into primary UI.
 */

import {
  cleanString,
  describeCompactionReason,
  describeCompactionStatus,
  describeCompactionStrategy,
  EXPLAIN_COPY,
  formatTokenCompact,
  LAYER_COPY,
  normalizeCompactionReasonCode,
  positiveInt,
  resolveCopy,
  buildCompactionPlainExplanation,
  computeCompactionTokenImpact,
  type CompactionTranslate,
  type CopyEntry,
} from './compaction-snapshot-summary';

export {
  adaptFallbackTranslator,
  buildCompactionPlainExplanation,
  CANONICAL_COMPACTION_REASON_CODES,
  computeCompactionTokenImpact,
  describeCompactionReason,
  describeCompactionStatus,
  describeCompactionStrategy,
  formatTokenCompact,
  isSyntheticCompactionArchiveId,
  isUnmeasuredCompactionCountKind,
  normalizeCompactionReasonCode,
  type CanonicalCompactionReasonCode,
  type CompactionFallbackTranslate,
  type CompactionPlainExplanation,
  type CompactionReasonCategory,
  type CompactionReasonInfo,
  type CompactionStatusInfo,
  type CompactionStatusTone,
  type CompactionStrategyInfo,
  type CompactionStrategyKind,
  type CompactionTranslate,
} from './compaction-snapshot-summary';

type Message = Record<string, any>;

export type SnapshotSegmentKey =
  | 'system'
  | 'tools'
  | 'memoryContext'
  | 'history'
  | 'toolOutputs'
  | 'currentTurn';

export type SnapshotFilterGroup =
  | 'summary'
  | 'conversation'
  | 'tools'
  | 'system';

export interface CompactionPhaseInfo {
  readonly code: string;
  readonly label: string;
}

export interface SnapshotCompositionSegment {
  readonly key: SnapshotSegmentKey;
  readonly label: string;
  readonly tokens: number;
  readonly pctOfSnapshot: number;
  readonly pctOfWindow: number | null;
  readonly messageCount: number;
}

export interface SnapshotTokenComposition {
  readonly totalTokens: number;
  readonly windowTokens: number | null;
  readonly windowUsagePct: number | null;
  readonly headroomTokens: number | null;
  readonly headroomPctOfWindow: number | null;
  readonly estimated: boolean;
  readonly segments: readonly SnapshotCompositionSegment[];
}

export interface SnapshotPreservedFacts {
  readonly objectiveAnchored: boolean;
  readonly decisions: readonly string[];
  readonly rejectedAlternatives: readonly string[];
  readonly touchedFiles: readonly string[];
  readonly unresolvedThreads: readonly string[];
  readonly hasAny: boolean;
}

export interface SnapshotClassifiedItem {
  readonly index: number;
  readonly role: string;
  readonly producerKind: string;
  readonly filterGroup: SnapshotFilterGroup;
  readonly estimatedTokens: number;
  readonly searchableText: string;
  readonly copyText: string;
  readonly message: Message;
}

export interface SnapshotSections {
  readonly continuitySummary: string;
  readonly preservedFacts: SnapshotPreservedFacts;
  readonly items: readonly SnapshotClassifiedItem[];
}

export interface CompactionTimestampInfo {
  readonly relative: string;
  readonly exact: string;
  readonly combined: string;
}

const PHASE_COPY: Readonly<Record<string, CopyEntry>> = {
  pre_turn: { key: 'compaction.phase.pre_turn', fallback: 'Pre-turn' },
  mid_turn: { key: 'compaction.phase.mid_turn', fallback: 'Mid-turn' },
  manual: { key: 'compaction.phase.manual', fallback: 'Manual' },
  background: { key: 'compaction.phase.background', fallback: 'Background' },
  reactive: { key: 'compaction.phase.reactive', fallback: 'Overflow recovery' },
};

const ROUTE_REASON_COPY: Readonly<Record<string, CopyEntry>> = {
  explicit: { key: 'compaction.routeReason.explicit', fallback: 'Selected configured summary model' },
  cheapest_qualified: { key: 'compaction.routeReason.cheapest_qualified', fallback: 'Auto-selected lowest-cost qualified model' },
  main_model: { key: 'compaction.routeReason.main_model', fallback: 'Reused active conversation model' },
  fallback_main: { key: 'compaction.routeReason.fallback_main', fallback: 'Summary model unavailable; fell back to main model' },
  unknown: { key: 'compaction.routeReason.unknown', fallback: 'Selected by default routing policy' },
};

const ROLE_COPY: Readonly<Record<string, CopyEntry>> = {
  system: { key: 'compaction.role.system', fallback: 'System' },
  user: { key: 'compaction.role.user', fallback: 'User' },
  assistant: { key: 'compaction.role.assistant', fallback: 'Assistant' },
  tool: { key: 'compaction.role.tool', fallback: 'Tool output' },
  function: { key: 'compaction.role.function', fallback: 'Function' },
  unknown: { key: 'compaction.role.unknown', fallback: 'Message' },
};

const SEGMENT_COPY: Readonly<Record<SnapshotSegmentKey | 'headroom', CopyEntry>> = {
  system: { key: 'compaction.segment.system', fallback: 'System prompt' },
  tools: { key: 'compaction.segment.tools', fallback: 'Tool definitions' },
  memoryContext: { key: 'compaction.segment.memoryContext', fallback: 'Memory & project context' },
  history: { key: 'compaction.segment.history', fallback: 'Conversation history' },
  toolOutputs: { key: 'compaction.segment.toolOutputs', fallback: 'Tool outputs' },
  currentTurn: { key: 'compaction.segment.currentTurn', fallback: 'Current turn' },
  headroom: { key: 'compaction.segment.headroom', fallback: 'Remaining window' },
};

const TIME_COPY = {
  justNow: { key: 'compaction.time.justNow', fallback: 'Just now' },
  minutesAgo: { key: 'compaction.time.minutesAgo', fallback: '{n}m ago' },
  hoursAgo: { key: 'compaction.time.hoursAgo', fallback: '{n}h ago' },
  daysAgo: { key: 'compaction.time.daysAgo', fallback: '{n}d ago' },
} as const;

export function describeCompactionPhase(
  source: Message | string | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionPhaseInfo {
  const raw = typeof source === 'string'
    ? cleanString(source)
    : cleanString(source?.receipt?.phase || source?.resultPhase || source?.phase || source?.trigger);
  const lower = raw.toLowerCase();
  let code = 'pre_turn';
  if (lower === 'mid_turn' || lower === 'mid-turn') code = 'mid_turn';
  else if (lower === 'manual' || lower === 'scheduled_manual') code = 'manual';
  else if (lower === 'background' || lower === 'episode_seal' || lower === 'era_rollup' || lower === 'fallback_seal') {
    code = 'background';
  } else if (lower === 'reactive' || lower === 'reactive_overflow' || lower === 'context_overflow') {
    code = 'reactive';
  } else if (lower === 'pre_turn' || lower === 'pre-turn' || lower === 'window' || lower === 'working_set') {
    code = 'pre_turn';
  }
  const entry = PHASE_COPY[code] ?? PHASE_COPY.pre_turn;
  return { code, label: resolveCopy(entry, translate) };
}

export function describeCompactionRouteReason(
  rawReason: unknown,
  translate?: CompactionTranslate | null,
): string {
  const lower = cleanString(rawReason).toLowerCase();
  if (!lower) return resolveCopy(ROUTE_REASON_COPY.unknown, translate);
  if (lower.includes('explicit') || lower.includes('override') || lower.includes('configured')) {
    return resolveCopy(ROUTE_REASON_COPY.explicit, translate);
  }
  if (lower.includes('cheapest') || lower.includes('qualified')) {
    return resolveCopy(ROUTE_REASON_COPY.cheapest_qualified, translate);
  }
  if (lower.includes('fallback')) {
    return resolveCopy(ROUTE_REASON_COPY.fallback_main, translate);
  }
  if (lower.includes('main')) {
    return resolveCopy(ROUTE_REASON_COPY.main_model, translate);
  }
  return resolveCopy(ROUTE_REASON_COPY.unknown, translate);
}

export function describeCompactionMessageRole(
  role: unknown,
  translate?: CompactionTranslate | null,
): string {
  const lower = cleanString(role).toLowerCase();
  const entry = ROLE_COPY[lower] ?? ROLE_COPY.unknown;
  return resolveCopy(entry, translate);
}

export function describeCompactionLayer(
  layer: unknown,
  translate?: CompactionTranslate | null,
): string {
  const key = cleanString(layer);
  const entry = LAYER_COPY[key] ?? LAYER_COPY.L2;
  return resolveCopy(entry, translate);
}

export function formatCompactionTimestamp(
  value: unknown,
  translate?: CompactionTranslate | null,
  nowMs: number = Date.now(),
): CompactionTimestampInfo {
  const numeric = Number(value);
  if (!Number.isFinite(numeric) || numeric <= 0) {
    return { relative: '', exact: '', combined: '' };
  }
  const millis = numeric < 1_000_000_000_000 ? numeric * 1000 : numeric;
  const date = new Date(millis);
  let exact = '';
  try {
    exact = date.toLocaleString(undefined, {
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
    });
  } catch {
    exact = date.toISOString().slice(5, 16).replace('T', ' ');
  }

  const diffSec = Math.max(0, Math.floor((nowMs - millis) / 1000));
  let relative: string;
  if (diffSec < 60) {
    relative = resolveCopy(TIME_COPY.justNow, translate);
  } else if (diffSec < 3600) {
    relative = resolveCopy(TIME_COPY.minutesAgo, translate, { n: Math.floor(diffSec / 60) });
  } else if (diffSec < 86_400) {
    relative = resolveCopy(TIME_COPY.hoursAgo, translate, { n: Math.floor(diffSec / 3600) });
  } else {
    relative = resolveCopy(TIME_COPY.daysAgo, translate, { n: Math.floor(diffSec / 86_400) });
  }

  return {
    relative,
    exact,
    combined: relative && exact ? `${relative} · ${exact}` : (exact || relative),
  };
}

/** Calibrated character-to-token estimate mirroring `packages/tofu-compaction/src/tokens.rs`. */
function estimateStringTokens(text: string): number {
  if (!text) return 0;
  let ascii = 0;
  let nonAscii = 0;
  for (let i = 0; i < text.length; i += 1) {
    if (text.charCodeAt(i) <= 0x7f) ascii += 1;
    else nonAscii += 1;
  }
  return Math.max(1, Math.ceil(ascii / 4 + nonAscii / 1.5));
}

function extractMessageText(message: Message): string {
  if (!message || typeof message !== 'object') return '';
  if (typeof message.content === 'string') return message.content;
  if (Array.isArray(message.content)) {
    const parts: string[] = [];
    for (const block of message.content) {
      if (block && typeof block === 'object') {
        if (block.type === 'text' && typeof block.text === 'string') {
          parts.push(block.text);
        } else if (block.type === 'image_url') {
          parts.push('[image]');
        }
      }
    }
    return parts.join('\n');
  }
  return '';
}

function estimateToolCallsTokens(message: Message): number {
  if (!Array.isArray(message?.tool_calls) || !message.tool_calls.length) return 0;
  let total = 0;
  for (const call of message.tool_calls) {
    const fn = call?.function || {};
    const name = typeof fn.name === 'string' ? fn.name : '';
    const args = typeof fn.arguments === 'string' ? fn.arguments : JSON.stringify(fn.arguments || {});
    total += estimateStringTokens(name) + estimateStringTokens(args) + 6;
  }
  return total;
}

function estimateContentTokens(message: Message): number {
  if (!message || typeof message !== 'object') return 0;
  let tokens = 4; // role/message framing
  if (typeof message.content === 'string') {
    tokens += estimateStringTokens(message.content);
  } else if (Array.isArray(message.content)) {
    for (const block of message.content) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        tokens += estimateStringTokens(block.text);
      } else if (block?.type === 'image_url') {
        tokens += 256;
      } else if (block != null) {
        tokens += estimateStringTokens(JSON.stringify(block));
      }
    }
  } else if (message.content != null) {
    tokens += estimateStringTokens(JSON.stringify(message.content));
  }
  if (typeof message.thinking === 'string' && message.thinking) {
    tokens += estimateStringTokens(message.thinking);
  }
  return tokens;
}

function isMemoryOrProjectSystemMessage(message: Message): boolean {
  if (message?._isMeta === true) return true;
  const text = extractMessageText(message).toLowerCase();
  return text.includes('<project_context')
    || text.includes('<memory')
    || text.includes('<working_facts')
    || text.includes('<rule_board')
    || text.includes('<compaction_handoff');
}

function isToolDefinitionSystemMessage(message: Message): boolean {
  const text = extractMessageText(message).toLowerCase();
  return text.includes('<tool_definitions')
    || text.includes('available tools:')
    || text.includes('"function_declarations"');
}

/** Strip outer `<compaction_handoff>` XML wrapper & boilerplate guidance for clean human display. */
export function stripHandoffEnvelope(raw: string): string {
  let text = cleanString(raw);
  if (!text) return '';
  text = text.replace(/^<compaction_handoff[^>]*>\s*/i, '');
  text = text.replace(/\s*<\/compaction_handoff>\s*$/i, '');
  text = text.replace(
    /^This is a system-generated summary of earlier conversation history\.[^\n]*\n+/i,
    '',
  );
  return text.trim();
}

/**
 * Compute proportional stacked token composition across 6 semantic categories
 * (System Prompt / Tool Definitions / Memory & Project Context / Conversation History /
 * Tool Outputs / Current Turn) with exact counts and `%` of window & snapshot.
 */
export function computeSnapshotTokenComposition(
  messages: readonly Message[],
  archive: Message = {},
  translate?: CompactionTranslate | null,
): SnapshotTokenComposition {
  const safeMessages = Array.isArray(messages) ? messages : [];
  const kinds = compactionMessageKinds(safeMessages as Message[], archive);
  const rawTokens: Record<SnapshotSegmentKey, number> = {
    system: 0,
    tools: 0,
    memoryContext: 0,
    history: 0,
    toolOutputs: 0,
    currentTurn: 0,
  };
  const counts: Record<SnapshotSegmentKey, number> = {
    system: 0,
    tools: 0,
    memoryContext: 0,
    history: 0,
    toolOutputs: 0,
    currentTurn: 0,
  };

  // Locate start of the trailing active user turn (non-meta user message).
  let currentTurnStart = -1;
  for (let i = safeMessages.length - 1; i >= 0; i -= 1) {
    const m = safeMessages[i];
    if (m?.role === 'user' && m?._isMeta !== true && kinds[i] === 'unknown') {
      currentTurnStart = i;
      break;
    }
  }

  for (let i = 0; i < safeMessages.length; i += 1) {
    const m = safeMessages[i] || {};
    const kind = kinds[i] || 'unknown';
    const role = cleanString(m.role).toLowerCase();
    const contentTok = estimateContentTokens(m);
    const toolCallTok = estimateToolCallsTokens(m);

    if (toolCallTok > 0) {
      rawTokens.toolOutputs += toolCallTok;
      counts.toolOutputs += 1;
    }

    if (kind === 'summary' || kind === 'recovery' || kind === 'history' || kind === 'runtime') {
      rawTokens.memoryContext += contentTok;
      counts.memoryContext += 1;
    } else if (role === 'system') {
      if (isToolDefinitionSystemMessage(m)) {
        rawTokens.tools += contentTok;
        counts.tools += 1;
      } else if (isMemoryOrProjectSystemMessage(m)) {
        rawTokens.memoryContext += contentTok;
        counts.memoryContext += 1;
      } else {
        rawTokens.system += contentTok;
        counts.system += 1;
      }
    } else if (role === 'tool' || role === 'function') {
      rawTokens.toolOutputs += contentTok;
      counts.toolOutputs += 1;
    } else if (currentTurnStart >= 0 && i >= currentTurnStart) {
      rawTokens.currentTurn += contentTok;
      counts.currentTurn += 1;
    } else {
      rawTokens.history += contentTok;
      counts.history += 1;
    }
  }

  const receipt = (archive?.receipt && typeof archive.receipt === 'object') ? archive.receipt : {};
  const budget = (receipt.contextBudget && typeof receipt.contextBudget === 'object') ? receipt.contextBudget : {};
  const tokenBreakdown = (receipt.tokenBreakdown && typeof receipt.tokenBreakdown === 'object')
    ? receipt.tokenBreakdown : {};

  // If the server recorded renderedPromptTokens > tokensAfter, the delta reflects
  // provider-injected system/tool-schema overhead not serialized in postMessages.
  const rawSum = Object.values(rawTokens).reduce((acc, v) => acc + v, 0);
  const authoritativeTotal = positiveInt(tokenBreakdown.after ?? archive?.tokensAfter);
  const scale = rawSum > 0 && authoritativeTotal > 0 ? authoritativeTotal / rawSum : 1;

  const scaled: Record<SnapshotSegmentKey, number> = {
    system: Math.round(rawTokens.system * scale),
    tools: Math.round(rawTokens.tools * scale),
    memoryContext: Math.round(rawTokens.memoryContext * scale),
    history: Math.round(rawTokens.history * scale),
    toolOutputs: Math.round(rawTokens.toolOutputs * scale),
    currentTurn: Math.round(rawTokens.currentTurn * scale),
  };

  // Account for explicit tool-definition overhead when present in context budget.
  const renderedPrompt = positiveInt(budget.renderedPromptTokens);
  if (renderedPrompt > authoritativeTotal && authoritativeTotal > 0 && scaled.tools === 0) {
    const schemaOverhead = renderedPrompt - authoritativeTotal;
    if (schemaOverhead > 0 && schemaOverhead < renderedPrompt * 0.6) {
      scaled.tools = schemaOverhead;
    }
  }

  const totalTokens = Object.values(scaled).reduce((acc, v) => acc + v, 0) || authoritativeTotal;
  const windowTokens = positiveInt(budget.routeWindowTokens ?? budget.hardCeilingTokens) || null;
  const windowUsagePct = windowTokens && totalTokens > 0
    ? Math.min(100, Math.round((totalTokens / windowTokens) * 1000) / 10)
    : null;
  const headroomTokens = windowTokens ? Math.max(0, windowTokens - totalTokens) : null;
  const headroomPctOfWindow = windowTokens && headroomTokens != null
    ? Math.max(0, Math.round((headroomTokens / windowTokens) * 1000) / 10)
    : null;

  const order: readonly SnapshotSegmentKey[] = [
    'system',
    'tools',
    'memoryContext',
    'history',
    'toolOutputs',
    'currentTurn',
  ];

  const segments: SnapshotCompositionSegment[] = order
    .filter((key) => scaled[key] > 0)
    .map((key) => ({
      key,
      label: resolveCopy(SEGMENT_COPY[key], translate),
      tokens: scaled[key],
      pctOfSnapshot: totalTokens > 0
        ? Math.round((scaled[key] / totalTokens) * 1000) / 10
        : 0,
      pctOfWindow: windowTokens
        ? Math.min(100, Math.round((scaled[key] / windowTokens) * 1000) / 10)
        : null,
      messageCount: counts[key],
    }));

  return {
    totalTokens,
    windowTokens,
    windowUsagePct,
    headroomTokens,
    headroomPctOfWindow,
    estimated: cleanString(tokenBreakdown.countKind || archive?.tokenCountKind) !== 'exact',
    segments,
  };
}

function uniqueStrings(values: readonly unknown[], limit = 16): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const val of values) {
    const str = cleanString(val);
    if (!str || seen.has(str)) continue;
    seen.add(str);
    out.push(str);
    if (out.length >= limit) break;
  }
  return out;
}

function classifyFilterGroup(role: string, kind: string): SnapshotFilterGroup {
  if (kind === 'summary' || kind === 'recovery' || kind === 'history' || kind === 'runtime') {
    return 'summary';
  }
  if (role === 'system') return 'system';
  if (role === 'tool' || role === 'function') return 'tools';
  return 'conversation';
}

function buildMessageCopyText(message: Message): string {
  const parts: string[] = [];
  if (Array.isArray(message.tool_calls) && message.tool_calls.length) {
    for (const tc of message.tool_calls) {
      const name = cleanString(tc?.function?.name) || '?';
      const args = typeof tc?.function?.arguments === 'string'
        ? tc.function.arguments
        : JSON.stringify(tc?.function?.arguments || {});
      parts.push(`${name}(${args})`);
    }
  }
  const text = extractMessageText(message);
  if (text) parts.push(text);
  return parts.join('\n\n').trim();
}

/**
 * Project snapshot messages + archive receipt into scannable, structured UI
 * sections: Active Continuity Summary, Preserved Facts, and filterable items.
 */
export function extractSnapshotSections(
  messages: readonly Message[],
  archive: Message = {},
): SnapshotSections {
  const safeMessages = Array.isArray(messages) ? messages : [];
  const kinds = compactionMessageKinds(safeMessages as Message[], archive);

  let continuitySummary = stripHandoffEnvelope(cleanString(archive?.summary));
  if (!continuitySummary) {
    for (let i = 0; i < safeMessages.length; i += 1) {
      if (kinds[i] === 'summary' || kinds[i] === 'recovery') {
        const candidate = stripHandoffEnvelope(extractMessageText(safeMessages[i]));
        if (candidate) {
          continuitySummary = candidate;
          break;
        }
      }
    }
  }

  const receipt = (archive?.receipt && typeof archive.receipt === 'object') ? archive.receipt : {};
  const retention = (receipt.retention && typeof receipt.retention === 'object') ? receipt.retention : {};
  const ledgerEpisode = (receipt.ledgerEpisode && typeof receipt.ledgerEpisode === 'object')
    ? receipt.ledgerEpisode : {};

  const objectiveAnchored = retention.objectiveAnchored === true;
  const decisions = uniqueStrings(
    Array.isArray(ledgerEpisode.pinnedDecisions) ? ledgerEpisode.pinnedDecisions : [],
  );
  const rejectedAlternatives = uniqueStrings(
    Array.isArray(ledgerEpisode.rejectedAlternatives) ? ledgerEpisode.rejectedAlternatives : [],
  );
  const touchedFiles = uniqueStrings([
    ...(Array.isArray(retention.recentFiles) ? retention.recentFiles : []),
    ...(Array.isArray(ledgerEpisode.touchedFiles) ? ledgerEpisode.touchedFiles : []),
  ]);
  const unresolvedThreads = uniqueStrings(
    Array.isArray(ledgerEpisode.unresolvedThreads) ? ledgerEpisode.unresolvedThreads : [],
  );

  const preservedFacts: SnapshotPreservedFacts = {
    objectiveAnchored,
    decisions,
    rejectedAlternatives,
    touchedFiles,
    unresolvedThreads,
    hasAny: objectiveAnchored
      || decisions.length > 0
      || rejectedAlternatives.length > 0
      || touchedFiles.length > 0
      || unresolvedThreads.length > 0,
  };

  const items: SnapshotClassifiedItem[] = safeMessages.map((m, index) => {
    const msg = m || {};
    const role = cleanString(msg.role).toLowerCase() || 'unknown';
    const producerKind = kinds[index] || 'unknown';
    const filterGroup = classifyFilterGroup(role, producerKind);
    const copyText = buildMessageCopyText(msg);
    const toolNames = Array.isArray(msg.tool_calls)
      ? msg.tool_calls.map((tc: Message) => cleanString(tc?.function?.name)).filter(Boolean).join(' ')
      : '';
    const searchableText = [
      role,
      producerKind,
      cleanString(msg.name),
      toolNames,
      copyText.slice(0, 4000),
    ].filter(Boolean).join(' ').toLowerCase();

    return {
      index,
      role,
      producerKind,
      filterGroup,
      estimatedTokens: estimateContentTokens(msg) + estimateToolCallsTokens(msg),
      searchableText,
      copyText,
      message: msg,
    };
  });

  return {
    continuitySummary,
    preservedFacts,
    items,
  };
}

/** Extract clean scannable key-value preview pairs for tool call arguments without raw JSON wall. */
export function summarizeToolArguments(rawArgs: unknown): {
  readonly summaryPairs: readonly { readonly key: string; readonly value: string }[];
  readonly rawText: string;
} {
  let parsed: Record<string, unknown> | null = null;
  let rawText = '';
  if (typeof rawArgs === 'string') {
    rawText = rawArgs;
    try {
      const val = JSON.parse(rawArgs);
      if (val && typeof val === 'object' && !Array.isArray(val)) {
        parsed = val as Record<string, unknown>;
      }
    } catch {
      parsed = null;
    }
  } else if (rawArgs && typeof rawArgs === 'object' && !Array.isArray(rawArgs)) {
    parsed = rawArgs as Record<string, unknown>;
    try {
      rawText = JSON.stringify(rawArgs, null, 2);
    } catch {
      rawText = '';
    }
  } else if (rawArgs != null) {
    rawText = String(rawArgs);
  }

  const summaryPairs: Array<{ readonly key: string; readonly value: string }> = [];
  if (parsed) {
    const entries = Object.entries(parsed).slice(0, 6);
    for (const [k, v] of entries) {
      let formatted: string;
      if (typeof v === 'string') {
        formatted = v.length > 120 ? `${v.slice(0, 120)}…` : v;
      } else if (typeof v === 'number' || typeof v === 'boolean') {
        formatted = String(v);
      } else if (Array.isArray(v)) {
        formatted = `[${v.length}]`;
      } else if (v && typeof v === 'object') {
        formatted = `{${Object.keys(v).length}}`;
      } else {
        formatted = 'null';
      }
      summaryPairs.push({ key: k, value: formatted });
    }
  }
  return { summaryPairs, rawText };
}

// ── Retained snapshot helpers (existing public contract) ─────────────────

function producerKind(message: Message, summaryKind: string): string {
  const handoff = message.role === 'user' && message._isMeta === true
    && message._compactionHandoff?.version === 'tofu.compaction-handoff/v1'
    && ['pre_turn', 'mid_turn'].includes(message._compactionHandoff?.phase)
    && typeof message.content === 'string';
  if (handoff) return summaryKind;
  if (message.role === 'assistant' && message._isCompactionSummary === true) return 'summary';
  if (message._isMeta === true && message._retainedUserHistoryVersion === 2
      && Array.isArray(message._retainedUserHistory)) return 'history';
  if (message._isMeta === true) return 'runtime';
  return 'unknown';
}

/** One render-local pass; no persistent cache or repeated per-row batch scans. */
export function compactionMessageKinds(messages: Message[], archive: Message = {}): string[] {
  const summaryKind = archive.receipt?.implementation === 'deterministic_recovery_receipt'
    ? 'recovery' : 'summary';
  const kinds = messages.map(message => producerKind(message || {}, summaryKind));
  for (let start = 0; start < messages.length; start++) {
    const message = messages[start];
    const calls = message?.tool_calls;
    if (message?.role !== 'assistant' || !Array.isArray(calls) || !calls.length) continue;
    let end = start + 1;
    while (end < messages.length && messages[end]?.role === 'tool') end++;
    // Display agrees with the backend legacy boundary: a whole synthetic
    // batch, not one matching call inside an open or mixed execution run.
    let complete = calls.length === end - start - 1;
    const counts = new Map<string, number>();
    if (complete) {
      for (const call of calls) {
        const id = typeof call?.id === 'string' ? call.id.trim() : '';
        if (!id || call?.function?.name !== 'context_compact') {
          complete = false;
          break;
        }
        counts.set(id, (counts.get(id) || 0) + 1);
      }
    }
    for (let index = start + 1; complete && index < end; index++) {
      const rawId = messages[index].tool_call_id;
      const id = typeof rawId === 'string' ? rawId.trim() : '';
      const remaining = counts.get(id) || 0;
      if (!remaining) complete = false;
      else counts.set(id, remaining - 1);
    }
    if (complete) {
      for (let index = start + 1; index < end; index++) kinds[index] = summaryKind;
    }
    start = end - 1;
  }
  return kinds;
}

export function compactionPostExport(archive: unknown, messages: unknown, postSnapshot: unknown) {
  return {
    archive, view: 'post',
    postSnapshot: postSnapshot ?? {
      stage: 'compaction_result', status: Array.isArray(messages) ? 'captured' : 'unavailable',
      includesRuntimeRecomposition: false, includesProviderAdaptation: false,
    },
    postMessages: Array.isArray(messages) ? messages : null,
  };
}

/** Scroll within the existing chronological list, without reordering its rows. */
export function jumpToCompactionSummary(container: HTMLElement): void {
  const target = container.querySelector<HTMLElement>(
    '[data-compaction-summary-card], [data-compaction-kind="summary"], [data-compaction-kind="recovery"]',
  );
  if (!target) return;
  target.tabIndex = -1;
  target.focus({ preventScroll: true });
  target.scrollIntoView?.({ block: 'nearest', behavior: 'auto' });
}

/** Single-authority bundle exposed to lazy runtime presenters via `featureRegistry`. */
export const compactionPresentation = Object.freeze({
  normalizeCompactionReasonCode,
  describeCompactionReason,
  describeCompactionStatus,
  describeCompactionStrategy,
  describeCompactionPhase,
  describeCompactionLayer,
  describeCompactionRouteReason,
  describeCompactionMessageRole,
  buildCompactionPlainExplanation,
  formatCompactionTimestamp,
  formatTokenCompact,
  computeCompactionTokenImpact,
  computeSnapshotTokenComposition,
  extractSnapshotSections,
  stripHandoffEnvelope,
  summarizeToolArguments,
  segmentHeadroomLabel: (translate?: CompactionTranslate | null) => resolveCopy(SEGMENT_COPY.headroom, translate),
  explainHeadingLabel: (translate?: CompactionTranslate | null) => resolveCopy(EXPLAIN_COPY.heading, translate),
});
