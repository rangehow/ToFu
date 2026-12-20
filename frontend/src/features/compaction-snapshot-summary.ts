/**
 * Compaction summary, strategy, layer, and plain-language explanation leaf
 * shared by lazy compaction presentation (`compaction-block.ts`,
 * `compaction-snapshot.ts`). Re-exports the eager core primitives from
 * `features/compaction-snapshot-core.ts` (single source of truth; Principle 4).
 */

import {
  cleanString,
  describeCompactionReason,
  describeCompactionStatus,
  positiveInt,
  REASON_CATALOG,
  resolveCopy,
  type CanonicalCompactionReasonCode,
  type CompactionTranslate,
  type CopyEntry,
} from './compaction-snapshot-core';

export {
  adaptFallbackTranslator,
  cleanString,
  computeCompactionTokenImpact,
  describeCompactionReason,
  describeCompactionStatus,
  formatTokenCompact,
  isSyntheticCompactionArchiveId,
  isUnmeasuredCompactionCountKind,
  normalizeCompactionReasonCode,
  positiveInt,
  resolveCopy,
  type CanonicalCompactionReasonCode,
  type CompactionFallbackTranslate,
  type CompactionReasonCategory,
  type CompactionReasonInfo,
  type CompactionStatusInfo,
  type CompactionStatusTone,
  type CompactionTranslate,
  type CopyEntry,
} from './compaction-snapshot-core';

type Message = Record<string, any>;

export type CompactionStrategyKind =
  | 'lossless'
  | 'summary'
  | 'fallback'
  | 'recovery'
  | 'none';

export interface CompactionStrategyInfo {
  readonly kind: CompactionStrategyKind;
  readonly label: string;
  readonly layerCode: string;
  readonly layerLabel: string;
  readonly rawStrategy: string;
  readonly rawImplementation: string;
}

export interface CompactionPlainExplanation {
  readonly why: string;
  readonly what: string;
  readonly combined: string;
}

export const CANONICAL_COMPACTION_REASON_CODES: readonly CanonicalCompactionReasonCode[] =
  Object.freeze(Object.keys(REASON_CATALOG) as CanonicalCompactionReasonCode[]);

const STRATEGY_COPY: Readonly<Record<CompactionStrategyKind, CopyEntry>> = {
  lossless: { key: 'compaction.strategy.lossless', fallback: 'Lossless folding' },
  summary: { key: 'compaction.strategy.summary', fallback: 'AI summary handoff' },
  fallback: { key: 'compaction.strategy.fallback', fallback: 'Fallback archive' },
  recovery: { key: 'compaction.strategy.recovery', fallback: 'Recovery trim' },
  none: { key: 'compaction.strategy.none', fallback: 'Unchanged' },
};

export const LAYER_COPY: Readonly<Record<string, CopyEntry>> = {
  L0: { key: 'compaction.layer.L0', fallback: 'L0 · Active context' },
  L1: { key: 'compaction.layer.L1', fallback: 'L1 · Lossless structure' },
  L2: { key: 'compaction.layer.L2', fallback: 'L2 · Episode summary' },
  L3: { key: 'compaction.layer.L3', fallback: 'L3 · Era rollup' },
  recovery: { key: 'compaction.layer.recovery', fallback: 'Recovery layer' },
};

export const EXPLAIN_COPY = {
  heading: { key: 'compaction.explain.heading', fallback: 'Why it ran & what changed' },
  keptPrefix: { key: 'compaction.explain.keptPrefix', fallback: 'Kept {items}' },
  archivedPrefix: { key: 'compaction.explain.archivedPrefix', fallback: 'Condensed {items}' },
  keptObjective: { key: 'compaction.explain.keptObjective', fallback: 'core goal' },
  keptRecentTurns: { key: 'compaction.explain.keptRecentTurns', fallback: '{n} recent turns' },
  keptUserMessages: { key: 'compaction.explain.keptUserMessages', fallback: '{n} key user messages' },
  keptDecisions: { key: 'compaction.explain.keptDecisions', fallback: '{n} pinned decisions' },
  keptFiles: { key: 'compaction.explain.keptFiles', fallback: '{n} touched file paths' },
  keptUnresolved: { key: 'compaction.explain.keptUnresolved', fallback: '{n} open threads' },
  keptDefault: { key: 'compaction.explain.keptDefault', fallback: 'active goals and recent turns' },
  archivedMessages: { key: 'compaction.explain.archivedMessages', fallback: '{n} earlier messages' },
  archivedSpans: { key: 'compaction.explain.archivedSpans', fallback: '{n} historical spans' },
  foldedTools: { key: 'compaction.explain.foldedTools', fallback: '{n} verbose tool rounds' },
  droppedMessages: { key: 'compaction.explain.droppedMessages', fallback: 'trimmed {n} redundant messages' },
  strippedImages: { key: 'compaction.explain.strippedImages', fallback: 'stripped {n} large images' },
  preservedAll: { key: 'compaction.explain.preservedAll', fallback: 'Kept the entire context intact with no history rewritten.' },
  separator: { key: 'compaction.explain.separator', fallback: ', ' },
  clauseJoin: { key: 'compaction.explain.clauseJoin', fallback: '; ' },
} as const;

export function describeCompactionStrategy(
  source: Message | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionStrategyInfo {
  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : record;
  const rawStrategy = cleanString(receipt.strategy || record.resultStrategy || record.strategy);
  const rawImplementation = cleanString(receipt.implementation || record.resultImplementation || record.implementation);
  const rawLayer = cleanString(receipt.layer || record.resultLayer || record.layer);
  const status = describeCompactionStatus(record, translate);

  const stratLower = rawStrategy.toLowerCase();
  const implLower = rawImplementation.toLowerCase();

  let kind: CompactionStrategyKind;
  if (status.tone === 'skipped' || status.tone === 'failed' || stratLower === 'none' || stratLower === 'noop') {
    kind = 'none';
  } else if (
    stratLower === 'fallback_seal'
    || implLower === 'deterministic_fallback'
    || implLower === 'deterministic_recovery_receipt'
  ) {
    kind = 'fallback';
  } else if (
    stratLower === 'head_truncate'
    || stratLower === 'deterministic_recovery'
    || stratLower.includes('truncate')
    || implLower.includes('head_truncate')
    || rawLayer === 'recovery'
  ) {
    kind = 'recovery';
  } else if (
    stratLower === 'l1_skeleton'
    || stratLower.includes('skeleton')
    || stratLower.includes('fold')
    || rawLayer === 'L1'
  ) {
    kind = 'lossless';
  } else {
    kind = 'summary';
  }

  const layerCode = rawLayer || (
    kind === 'recovery' ? 'recovery'
      : kind === 'lossless' ? 'L1'
        : kind === 'none' ? 'L0'
          : 'L2'
  );
  const layerEntry = LAYER_COPY[layerCode] ?? LAYER_COPY.L2;

  return {
    kind,
    label: resolveCopy(STRATEGY_COPY[kind], translate),
    layerCode,
    layerLabel: resolveCopy(layerEntry, translate),
    rawStrategy,
    rawImplementation,
  };
}

export function buildCompactionPlainExplanation(
  source: Message | null | undefined,
  translate?: CompactionTranslate | null,
): CompactionPlainExplanation {
  const record = (source && typeof source === 'object') ? source : {};
  const receipt = (record.receipt && typeof record.receipt === 'object') ? record.receipt : record;
  const reason = describeCompactionReason(record, translate);
  const status = describeCompactionStatus(record, translate);

  const why = reason.description;
  if (status.tone === 'skipped' || status.tone === 'failed') {
    const what = resolveCopy(EXPLAIN_COPY.preservedAll, translate);
    return { why, what, combined: `${why} ${what}`.trim() };
  }

  const retention = (receipt.retention && typeof receipt.retention === 'object') ? receipt.retention : {};
  const itemCounts = (receipt.itemCounts && typeof receipt.itemCounts === 'object') ? receipt.itemCounts : {};
  const recovery = (receipt.recovery && typeof receipt.recovery === 'object') ? receipt.recovery : {};
  const ledgerEpisode = (receipt.ledgerEpisode && typeof receipt.ledgerEpisode === 'object') ? receipt.ledgerEpisode : {};

  const sep = resolveCopy(EXPLAIN_COPY.separator, translate);
  const joiner = resolveCopy(EXPLAIN_COPY.clauseJoin, translate);

  const keptParts: string[] = [];
  if (retention.objectiveAnchored === true) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptObjective, translate));
  }
  const preservedTurns = positiveInt(itemCounts.preservedTurns ?? retention.preservedTurns);
  if (preservedTurns > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptRecentTurns, translate, { n: preservedTurns }));
  }
  const retainedUsers = positiveInt(itemCounts.retainedUserMessages ?? retention.retainedUserMessages);
  if (retainedUsers > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptUserMessages, translate, { n: retainedUsers }));
  }
  const decisionsCount = Array.isArray(ledgerEpisode.pinnedDecisions) ? ledgerEpisode.pinnedDecisions.length : 0;
  if (decisionsCount > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptDecisions, translate, { n: decisionsCount }));
  }
  const filesList = Array.isArray(retention.recentFiles) && retention.recentFiles.length
    ? retention.recentFiles
    : (Array.isArray(ledgerEpisode.touchedFiles) ? ledgerEpisode.touchedFiles : []);
  if (filesList.length > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptFiles, translate, { n: filesList.length }));
  }
  const unresolvedCount = Array.isArray(ledgerEpisode.unresolvedThreads) ? ledgerEpisode.unresolvedThreads.length : 0;
  if (unresolvedCount > 0) {
    keptParts.push(resolveCopy(EXPLAIN_COPY.keptUnresolved, translate, { n: unresolvedCount }));
  }

  const archivedParts: string[] = [];
  const summarizedMsgs = positiveInt(itemCounts.archivedMessages ?? retention.summarizedMessages);
  const msgsBefore = positiveInt(record.msgsBefore ?? record.messagesBefore);
  const msgsAfter = positiveInt(record.msgsAfter ?? record.messagesAfter);
  const inferredArchived = summarizedMsgs || (msgsBefore > msgsAfter ? msgsBefore - msgsAfter : 0);
  if (inferredArchived > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.archivedMessages, translate, { n: inferredArchived }));
  }
  const archivedSpans = positiveInt(itemCounts.archivedSpans ?? ledgerEpisode.spanCount);
  if (archivedSpans > 0 && inferredArchived === 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.archivedSpans, translate, { n: archivedSpans }));
  }
  const foldedTools = positiveInt(
    itemCounts.foldedToolRounds ?? retention.foldedToolRounds ?? record.foldedToolRounds,
  );
  if (foldedTools > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.foldedTools, translate, { n: foldedTools }));
  }
  const droppedMsgs = positiveInt(itemCounts.droppedMessages ?? recovery.droppedMessages);
  if (droppedMsgs > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.droppedMessages, translate, { n: droppedMsgs }));
  }
  const strippedImages = positiveInt(itemCounts.strippedImages ?? recovery.strippedImages);
  if (strippedImages > 0) {
    archivedParts.push(resolveCopy(EXPLAIN_COPY.strippedImages, translate, { n: strippedImages }));
  }

  const clauses: string[] = [];
  if (archivedParts.length > 0) {
    clauses.push(resolveCopy(EXPLAIN_COPY.archivedPrefix, translate, { items: archivedParts.join(sep) }));
  }
  if (keptParts.length > 0) {
    clauses.push(resolveCopy(EXPLAIN_COPY.keptPrefix, translate, { items: keptParts.join(sep) }));
  } else if (archivedParts.length > 0) {
    clauses.push(resolveCopy(EXPLAIN_COPY.keptPrefix, translate, {
      items: resolveCopy(EXPLAIN_COPY.keptDefault, translate),
    }));
  }

  const what = clauses.join(joiner);
  return {
    why,
    what,
    combined: what ? `${why} ${what}` : why,
  };
}
