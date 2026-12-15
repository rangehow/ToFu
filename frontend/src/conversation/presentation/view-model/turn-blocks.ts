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

const turnBlocksMemo = new WeakMap<TurnRecord, TurnBlocksMemoEntry>();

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
  const segments = selectTerminalPresentationSegments(turn, turn.projection.segments ?? []);
  // Oversized terminal events can settle content while retaining an older
  // segment checkpoint, and live streaming text_tail deltas advance top-level
  // `projection.thinking` / `projection.content` without rewriting `segments`
  // until the next structural frame (`packages/tofu-db/src/turn/text_tail.rs`).
  // Project those live accumulators into the canonical terminal segment slots
  // without mutating authority so streamed reasoning/prose is visible from the
  // first delta and after snapshot reloads.
  const settled = ['completed', 'interrupted', 'truncated', 'failed'].includes(turn.status);
  const content = typeof turn.projection.content === 'string' ? turn.projection.content : '';
  const thinking = typeof turn.projection.thinking === 'string' ? turn.projection.thinking : '';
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
  turnBlocksMemo.set(turn, { translationMode, translationActivity, blocks });
  return blocks;
}
