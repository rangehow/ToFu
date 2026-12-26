/**
 * WeakMap-memoized Turn block selection. Owns projection pipeline order and local
 * translation cache keys; never mutates TurnStore.
 * Entry: selectTurnBlocks.
 * Dependencies: conversation-sync.generated, transient-turn, types, projection-values,
 * segment-blocks, program-blocks, projection-sidecars, block-coalescing. */
import {
  type TurnRecord,
} from '../../../api/conversation-sync.generated';
import {
  transientTurnPresentation,
} from '../../domain/transient-turn';
import {
  type ConversationBlockViewModel,
  type TranslationDisplayMode,
  type TranslationActivity,
  type ConversationViewModelDiagnostics,
} from './types';
import {
  claimedBlockId,
} from './projection-values';
import {
  richToolRoundsBySegment,
  blockFromSegment,
} from './segment-blocks';
import {
  addProgramBlocks,
} from './program-blocks';
import {
  addProjectionSidecarBlocks,
} from './projection-sidecars';
import { integrateContextProvenance } from '../context-provenance';
import { effectiveGatewayToolArgs, isBatchExecutionGateway } from '../execution-gateway';

import { isDuplicatedInboxDeliveryNote } from '../context-note-grouping';

import { toolEffectNotice } from '../tool-effect-presentation';

import { selectTerminalPresentationSegments } from './terminal-segment-presentation';
import { stripAssistantControlTokens } from '../lead-signal-classification';
import {
  coalesceAdjacentThinkingBlocks,
  coalesceAdjacentSystemNoteBlocks,
  coalesceAdjacentRetryActivityBlocks,
  settleThinkingActivity,
} from './block-coalescing';

/* Per-Turn projection cache.
 *
 * The reducer preserves a Turn object's identity whenever its projection is
 * unchanged, so a WeakMap keyed on the Turn object is a bounded, self-evicting
 * memo.  Without it every animation frame re-parses the entire segment array —
 * `selectTurnBlocks` is ~75% of the view-model cost on a long conversation —
 * even though a streaming delta only ever touches the tail Turn.  Caching also
 * keeps block object identities stable, which lets the keyed Surface skip its
 * structural comparison for untouched Turns.
 *
 * The only other inputs are the per-Turn display mode and translation activity,
 * both compared before reuse.  `diagnostics` is report-only (duplicate block-id
 * warnings), so a cache hit intentionally does not re-report. */
interface TurnBlocksMemoEntry {
  translationMode: TranslationDisplayMode;
  translationActivity: TranslationActivity | undefined;
  blocks: ReadonlyArray<ConversationBlockViewModel>;
}

interface StreamingPrefixMemoEntry {
  turn: TurnRecord;
  translationMode: TranslationDisplayMode;
  translationActivity: TranslationActivity | undefined;
  blocks: ReadonlyArray<ConversationBlockViewModel>;
  prefixEnd: number;
  hasTerminalTextSlot: boolean;
  tailHasContent: boolean;
  hasTerminalThinking: boolean;
  lastPrefixKind: ConversationBlockViewModel['kind'] | null;
  terminalThinkingBlock: ConversationBlockViewModel | null;
  terminalTextBlock: ConversationBlockViewModel | null;
  liveStatusBlock: ConversationBlockViewModel | null;
  thinkingText: string;
  contentText: string;
}

const turnBlocksMemo = new WeakMap<TurnRecord, TurnBlocksMemoEntry>();
// Keyed on the immutable `turn.projection.segments` array reference so pure
// live streaming text/thinking deltas reuse all prior settled block objects by
// exact `Object.is` identity instead of rebuilding every block on every frame.
const streamingPrefixMemo = new WeakMap<
  NonNullable<TurnRecord['projection']['segments']>,
  StreamingPrefixMemoEntry
>();

function sameStreamingNonTailInputs(prev: TurnRecord, next: TurnRecord): boolean {
  if (prev.turnId !== next.turnId
      || prev.actor !== next.actor
      || prev.status !== next.status
      || prev.currentAttemptId !== next.currentAttemptId
      || prev.settlement !== next.settlement) {
    return false;
  }
  const a = prev.projection;
  const b = next.projection;
  return a.toolRounds === b.toolRounds
    && a._inboxInjects === b._inboxInjects
    && a._peerInjects === b._peerInjects
    && a._userSteerInjects === b._userSteerInjects
    && a._bgCommandInjects === b._bgCommandInjects
    && a._stallNudges === b._stallNudges
    && a.fileChanges === b.fileChanges
    && a.modifiedFiles === b.modifiedFiles
    && a.activityTimeline === b.activityTimeline
    && a.fallbackModel === b.fallbackModel
    && a.fallbackFrom === b.fallbackFrom
    && a.fallbackReason === b.fallbackReason
    && a.fallbackKind === b.fallbackKind
    && a.timingTrace === b.timingTrace
    && a.routeSnapshot === b.routeSnapshot
    && a.contextSnapshot === b.contextSnapshot
    && a.attachments === b.attachments
    && a.images === b.images
    && a.videos === b.videos
    && a.pdfTexts === b.pdfTexts
    && a.convRefs === b.convRefs
    && a.replyQuotes === b.replyQuotes
    && a.provenance === b.provenance
    && a.origin === b.origin
    && a.proposedPlan === b.proposedPlan
    && a.planExecution === b.planExecution
    && a.sessionBoundary === b.sessionBoundary
    && a.imageGeneration === b.imageGeneration
    && a.rolledBack === b.rolledBack
    && a.controlOutcome === b.controlOutcome
    && a.translation === b.translation
    && a.translatedContent === b.translatedContent;
}

function tryBuildStreamingDeltaBlocks(
  turn: TurnRecord,
  rawSegments: NonNullable<TurnRecord['projection']['segments']>,
  thinking: string,
  content: string,
  translationMode: TranslationDisplayMode,
  translationActivity: TranslationActivity | undefined,
): ReadonlyArray<ConversationBlockViewModel> | null {
  if (rawSegments.length === 0) return null;
  if (turn.projection.translatedContent || turn.projection.translation
      || turn.projection.proposedPlan || translationActivity) {
    return null;
  }
  const prev = streamingPrefixMemo.get(rawSegments);
  if (!prev) return null;
  if (prev.translationMode !== translationMode
      || prev.translationActivity !== translationActivity
      || !sameStreamingNonTailInputs(prev.turn, turn)) {
    return null;
  }
  if (!prev.hasTerminalTextSlot && (!prev.terminalThinkingBlock || thinking !== prev.thinkingText)
      && (!prev.terminalTextBlock || content !== prev.contentText)) {
    return null;
  }

  let nextThinkingBlock: ConversationBlockViewModel | null = null;
  if (thinking && (prev.hasTerminalTextSlot || prev.terminalThinkingBlock)) {
    if (thinking === prev.thinkingText && prev.terminalThinkingBlock) {
      nextThinkingBlock = prev.terminalThinkingBlock;
    } else if (thinking.trim()) {
      // Avoid coalescing edge case when a thinking tail newly appears directly
      // after a preceding thinking block.
      if (!prev.hasTerminalThinking && prev.lastPrefixKind === 'thinking') {
        return null;
      }
      nextThinkingBlock = {
        blockId: 'thinking:terminal',
        kind: 'thinking',
        identitySource: 'contract',
        source: {
          type: 'thinking',
          blockId: 'thinking:terminal',
          text: thinking,
          deliverable: false,
          terminal: true,
        },
        memberBlockIds: ['thinking:terminal'],
        markdown: thinking,
        displayMarkdown: thinking,
        displayMode: 'original',
        terminal: false,
      };
    }
  }

  let nextTextBlock: ConversationBlockViewModel | null = null;
  if (content && (prev.hasTerminalTextSlot || prev.terminalTextBlock)) {
    if (content === prev.contentText && prev.terminalTextBlock) {
      nextTextBlock = prev.terminalTextBlock;
    } else {
      let cleanedRaw = content;
      let cleanedDisplay = content;
      if (turn.actor === 'assistant') {
        const stripped = stripAssistantControlTokens(content, turn.projection.controlOutcome);
        if (stripped.isSilent || !stripped.cleaned.trim()) {
          cleanedDisplay = '';
        } else {
          cleanedRaw = stripped.cleaned;
          cleanedDisplay = stripped.cleaned;
        }
      }
      if (cleanedDisplay.trim()) {
        nextTextBlock = {
          blockId: 'text:terminal',
          kind: 'text',
          identitySource: 'contract',
          source: {
            type: 'text',
            blockId: 'text:terminal',
            text: content,
            deliverable: true,
            terminal: true,
          },
          markdown: cleanedRaw,
          displayMarkdown: cleanedDisplay,
          displayMode: 'original',
          deliverable: false,
          terminal: true,
          resumable: false,
        };
      }
    }
  }

  const nextTailHasContent = Boolean(nextThinkingBlock || nextTextBlock);
  // If tail presence flips between empty and non-empty, `settleThinkingActivity`
  // could flip `terminal` on an earlier thinking block in the prefix; bail to full path.
  if (nextTailHasContent !== prev.tailHasContent) return null;

  if (nextThinkingBlock && nextThinkingBlock.kind === 'thinking') {
    const desiredTerminal = Boolean(nextTextBlock);
    if (nextThinkingBlock.terminal !== desiredTerminal) {
      nextThinkingBlock = { ...nextThinkingBlock, terminal: desiredTerminal };
    }
  }

  const transient = transientTurnPresentation(turn);
  let nextLiveStatusBlock: ConversationBlockViewModel | null = null;
  if (transient) {
    if (prev.liveStatusBlock && prev.liveStatusBlock.kind === 'live-status'
        && prev.liveStatusBlock.value === transient) {
      nextLiveStatusBlock = prev.liveStatusBlock;
    } else {
      nextLiveStatusBlock = {
        blockId: 'live-status',
        kind: 'live-status',
        identitySource: 'contract',
        source: transient,
        value: transient,
      };
    }
  }

  const nextBlocks = prev.blocks.slice(0, prev.prefixEnd);
  if (nextThinkingBlock) nextBlocks.push(nextThinkingBlock);
  if (nextTextBlock) nextBlocks.push(nextTextBlock);
  if (nextLiveStatusBlock) nextBlocks.push(nextLiveStatusBlock);

  streamingPrefixMemo.set(rawSegments, {
    turn,
    translationMode,
    translationActivity,
    blocks: nextBlocks,
    prefixEnd: prev.prefixEnd,
    hasTerminalTextSlot: prev.hasTerminalTextSlot,
    tailHasContent: nextTailHasContent,
    hasTerminalThinking: Boolean(nextThinkingBlock),
    lastPrefixKind: prev.lastPrefixKind,
    terminalThinkingBlock: nextThinkingBlock,
    terminalTextBlock: nextTextBlock,
    liveStatusBlock: nextLiveStatusBlock,
    thinkingText: thinking,
    contentText: content,
  });
  return nextBlocks;
}

function captureStreamingPrefixMemo(
  turn: TurnRecord,
  rawSegments: NonNullable<TurnRecord['projection']['segments']>,
  thinking: string,
  content: string,
  translationMode: TranslationDisplayMode,
  translationActivity: TranslationActivity | undefined,
  blocks: ReadonlyArray<ConversationBlockViewModel>,
): void {
  if (rawSegments.length === 0) return;
  if (turn.projection.translatedContent || turn.projection.translation
      || turn.projection.proposedPlan || translationActivity) {
    return;
  }
  // Only cache when raw terminal segments have no stored translations or custom blockIds.
  for (const seg of rawSegments) {
    if ((seg.type === 'thinking' || seg.type === 'text')
        && (seg.terminal || seg.blockId === 'thinking:terminal' || seg.blockId === 'text:terminal')
        && (seg.translatedText || seg.blockId !== `${seg.type}:terminal`)) {
      return;
    }
  }
  let end = blocks.length;
  let liveStatusBlock: ConversationBlockViewModel | null = null;
  if (end > 0 && blocks[end - 1].kind === 'live-status' && blocks[end - 1].blockId === 'live-status') {
    liveStatusBlock = blocks[end - 1];
    end -= 1;
  }
  let terminalTextBlock: ConversationBlockViewModel | null = null;
  if (end > 0 && blocks[end - 1].kind === 'text' && blocks[end - 1].blockId === 'text:terminal') {
    terminalTextBlock = blocks[end - 1];
    end -= 1;
  }
  let terminalThinkingBlock: ConversationBlockViewModel | null = null;
  if (end > 0) {
    const tailThink = blocks[end - 1];
    if (tailThink.kind === 'thinking'
        && tailThink.blockId === 'thinking:terminal'
        && tailThink.memberBlockIds.length === 1) {
      terminalThinkingBlock = tailThink;
      end -= 1;
    }
  }
  // Reject if a terminal block or live-status appears earlier in the prefix.
  for (let i = 0; i < end; i += 1) {
    const id = blocks[i].blockId;
    if (id === 'thinking:terminal' || id === 'text:terminal' || id === 'live-status') {
      return;
    }
  }
  const hasTerminalTextSlot = rawSegments.some(
    s => s.type === 'text' && (s.terminal || s.blockId === 'text:terminal'),
  );
  streamingPrefixMemo.set(rawSegments, {
    turn,
    translationMode,
    translationActivity,
    blocks,
    prefixEnd: end,
    hasTerminalTextSlot,
    tailHasContent: Boolean(terminalThinkingBlock || terminalTextBlock),
    hasTerminalThinking: Boolean(terminalThinkingBlock),
    lastPrefixKind: end > 0 ? blocks[end - 1].kind : null,
    terminalThinkingBlock,
    terminalTextBlock,
    liveStatusBlock,
    thinkingText: thinking,
    contentText: content,
  });
}

export function selectTurnBlocks(
  turn: TurnRecord,
  diagnostics: ConversationViewModelDiagnostics = {},
  translationMode: TranslationDisplayMode = turn.actor === 'human'
    ? 'original' : 'translated',
  translationActivity?: TranslationActivity,
): ReadonlyArray<ConversationBlockViewModel> {
  const cached = turnBlocksMemo.get(turn);
  if (cached
      && cached.translationMode === translationMode
      && cached.translationActivity === translationActivity) {
    return cached.blocks;
  }
  const settled = ['completed', 'interrupted', 'truncated', 'failed'].includes(turn.status);
  const content = typeof turn.projection.content === 'string' ? turn.projection.content : '';
  const thinking = typeof turn.projection.thinking === 'string' ? turn.projection.thinking : '';
  const rawSegments = turn.projection.segments;
  if (!settled && !turn.projection.compaction && turn.actor !== 'human' && Array.isArray(rawSegments)) {
    const fastBlocks = tryBuildStreamingDeltaBlocks(
      turn, rawSegments, thinking, content, translationMode, translationActivity,
    );
    if (fastBlocks) {
      turnBlocksMemo.set(turn, { translationMode, translationActivity, blocks: fastBlocks });
      return fastBlocks;
    }
  }
  const segments = selectTerminalPresentationSegments(turn, rawSegments ?? []);
  // Oversized terminal events can settle content while retaining an older
  // segment checkpoint, and live streaming text_tail deltas advance top-level
  // `projection.thinking` / `projection.content` without rewriting `segments`
  // until the next structural frame (`packages/tofu-db/src/turn/text_tail.rs`).
  // Project those live accumulators into the canonical terminal segment slots
  // without mutating authority so streamed reasoning/prose is visible from the
  // first delta and after snapshot reloads.
  let displaySegments = segments;
  if (!turn.projection.compaction) {
    if (settled) {
      if (content.trim() && !segments.some(s => s.type === 'text' && (s.terminal || s.deliverable))) {
        displaySegments = [...segments, { type: 'text' as const, blockId: 'text:terminal', text: content, terminal: true, deliverable: true }];
      }
    } else if (turn.actor !== 'human' && (thinking || content)) {
      let next: Array<(typeof segments)[number]> | null = null;
      const mut = () => (next ??= segments.slice());
      const hasTerminalTextSlot = segments.length === 0
        || segments.some(s => s.type === 'text' && (s.terminal || s.blockId === 'text:terminal'));
      const syncTerminal = (type: 'thinking' | 'text', value: string, allowInsert: boolean, beforeText: boolean) => {
        if (!value) return;
        const list = next ?? segments;
        const blockId = `${type}:terminal`;
        const idx = list.findIndex(s => s.type === type && (s.terminal || s.blockId === blockId));
        if (idx >= 0) {
          if (list[idx]!.text !== value) mut()[idx] = { ...list[idx]!, text: value };
        } else if (allowInsert) {
          const seg = { type, blockId, text: value, deliverable: type === 'text', terminal: true };
          const target = mut();
          const textIdx = beforeText ? target.findIndex(s => s.type === 'text' && (s.terminal || s.blockId === 'text:terminal')) : -1;
          if (textIdx >= 0) target.splice(textIdx, 0, seg); else target.push(seg);
        }
      };
      // Live text_tail deltas update top-level `thinking`/`content` without
      // rewriting `segments`. Only materialize missing terminal slots when the
      // turn has a live terminal slot (or empty segments), never after an older
      // tool-only checkpoint that deliberately has no terminal text slot.
      syncTerminal('thinking', thinking, hasTerminalTextSlot, true);
      syncTerminal('text', content, hasTerminalTextSlot, false);
      if (next) displaySegments = next;
    }
  }
  const claims = new Map<string, number>();

  const richRoundsBySegment = richToolRoundsBySegment(turn, displaySegments);
  const inboxReceipts = turn.projection._inboxInjects ?? [];
  const peerReceipts = turn.projection._peerInjects ?? [];
  const hasPrograms = (turn.projection.toolRounds ?? []).some(round => round._programSynthetic === true);
  const blocks = displaySegments.flatMap((segment, index): ConversationBlockViewModel[] => {
    if (turn.projection.compaction && segment.type === 'text'
        && (segment.terminal || segment.deliverable)) return [];
    if (segment.type === 'system_note'
        && isDuplicatedInboxDeliveryNote(segment, inboxReceipts, peerReceipts)) return [];
    // Batches are protocol containers; their child cards and failure activity
    // remain visible. Keep unknown unified arguments rather than guessing.
    if (!hasPrograms && segment.type === 'tool_use' && isBatchExecutionGateway({
      toolName: segment.name, toolArgs: effectiveGatewayToolArgs(segment.input, richRoundsBySegment[index]?.toolArgs),
    })) return [];
    const block = blockFromSegment(
      turn, segment, index, claims, diagnostics, translationMode,
      translationActivity, richRoundsBySegment,
    );

    if (block.kind === 'text' && turn.actor === 'assistant') {
      const control = turn.projection.controlOutcome;
      const strippedDisplay = stripAssistantControlTokens(block.displayMarkdown, control);
      if (strippedDisplay.isSilent || !strippedDisplay.cleaned.trim()) return [];
      const strippedRaw = stripAssistantControlTokens(block.markdown, control);
      const nextBlock = (strippedDisplay.cleaned !== block.displayMarkdown
          || strippedRaw.cleaned !== block.markdown)
        ? {
          ...block,
          markdown: strippedRaw.cleaned,
          displayMarkdown: strippedDisplay.cleaned,
        }
        : block;
      if (nextBlock.deliverable && !settled) {
        return [{ ...nextBlock, deliverable: false }];
      }
      return [nextBlock];
    }

    /* Empty stream placeholders have no visual authority. Live progress is a
     * dedicated block, so retaining blank prose/thinking here only creates an
     * empty body between the header and the status surface. */
    if ((block.kind === 'text' || block.kind === 'thinking')
        && !block.displayMarkdown.trim()) return [];
    // The live accumulator is named text:terminal and carries deliverable=true
    // even before the model decides whether to call another tool. Only settled
    // Turn authority can promote it to answer chrome (including the bilingual
    // disclosure). Translation timing never grants that identity. Keep the
    // source flags untouched; this projected bit also invalidates keyed DOM
    // equality when settlement/resume changes status without changing prose.
    if (block.kind === 'text' && block.deliverable && !settled) {
      return [{ ...block, deliverable: false }];
    }
    return [block];
  });
  addProgramBlocks(turn, blocks, claims, diagnostics);
  addProjectionSidecarBlocks(
    turn, blocks, claims, diagnostics, translationMode, translationActivity,
  );
  coalesceAdjacentThinkingBlocks(blocks);
  coalesceAdjacentSystemNoteBlocks(blocks);

  integrateContextProvenance(blocks);
  coalesceAdjacentRetryActivityBlocks(blocks);
  settleThinkingActivity(turn, blocks);
  const transient = transientTurnPresentation(turn);
  if (transient) {
    blocks.push({
      blockId: claimedBlockId(
        turn.turnId, 'live-status', 'contract', claims, diagnostics,
      ),
      kind: 'live-status',
      identitySource: 'contract',
      source: transient,
      value: transient,
    });
  }
  // Tool results can be unchanged while their containing attempt settles.
  // Include recovery copy in the semantic block key so Surface repaints it.
  blocks.forEach((block, index) => {
    if (block.kind === 'tool' || block.kind === 'program') {
      blocks[index] = { ...block, effectNotice: toolEffectNotice(block.round?.executionEffect, turn.status, block.round?.status) };
    }
  });
  if (!settled && !turn.projection.compaction && turn.actor !== 'human' && Array.isArray(rawSegments)) {
    captureStreamingPrefixMemo(
      turn, rawSegments, thinking, content, translationMode, translationActivity, blocks,
    );
  }
  turnBlocksMemo.set(turn, { translationMode, translationActivity, blocks });
  return blocks;
}
