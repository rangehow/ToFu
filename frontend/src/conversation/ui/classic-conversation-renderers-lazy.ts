/**
 * Startup-slim conversation block renderer facade for the live browser shell.
 * Keeps core first-paint block renderers (text, thinking, context, chrome,
 * change receipts, compaction) synchronous while dynamically loading secondary
 * block families (tool/program, activity, system notes, media/image-gen,
 * workflow/queue, plan blocks, coordinator report, machine brief) on first use.
 *
 * `classic-conversation-renderers.ts` stays 100% synchronous for direct unit
 * and golden-rendering specs.
 */
import {
  disposeRichMarkdownIfLoaded,
  disposeRichResponseIfLoaded,
} from '../../rich-response/detect';
import type { ConversationSurfaceRenderers } from './surface-contracts';
import type { ClassicConversationRendererPorts } from './renderers/ports';
import {
  renderOriginBlock,
  renderContextBlock,
  renderContextRail,
} from './renderers/context-blocks';
import { renderCompactionBlock } from './renderers/compaction-block';
import {
  renderTextBlock,
  disposeThinkingBody,
  renderThinkingBlock,
  renderLiveStatusBlock,
} from './renderers/text-blocks';
import {
  renderFileChangesBlock,
  renderProvenanceBlock,
  renderRolledBackBlock,
} from './renderers/change-receipt-blocks';
import {
  renderClassicTurnAvatar,
  renderTurnHeader,
  renderTurnActions,
  renderTurnFooter,
} from './renderers/turn-chrome';

type ToolBlocksModule = typeof import('./renderers/tool-blocks');
type LazyToolResultModule = typeof import('./lazy-tool-result');
type ToolEffectNoticeModule = typeof import('./renderers/tool-effect-notice');
type ActivityBlockModule = typeof import('./renderers/activity-block');
type UsageRecoveryModule = typeof import('./renderers/usage-recovery-notice');
type SystemNoteBlocksModule = typeof import('./renderers/system-note-blocks');
type MediaBlocksModule = typeof import('./renderers/media-blocks');
type WorkflowBlocksModule = typeof import('./renderers/workflow-blocks');
type GoalRecoveryModule = typeof import('./renderers/goal-recovery-notice');
type PlanBlocksModule = typeof import('./renderers/plan-blocks');
type CoordinatorReportModule = typeof import('./renderers/coordinator-report-block');
type MachineBriefModule = typeof import('./renderers/machine-brief-block');

function createLazyLoader<T>(load: () => Promise<T>) {
  let loaded: T | null = null;
  let pending: Promise<T> | null = null;
  return {
    get(): T | null { return loaded; },
    load(): Promise<T> {
      if (loaded) return Promise.resolve(loaded);
      if (!pending) {
        const next = load().then((mod) => {
          loaded = mod;
          return mod;
        }).catch((error: unknown) => {
          if (pending === next) pending = null;
          throw error;
        });
        pending = next;
      }
      return pending;
    },
  };
}

const toolBlocksLoader = createLazyLoader<ToolBlocksModule>(() => import('./renderers/tool-blocks'));
const lazyToolResultLoader = createLazyLoader<LazyToolResultModule>(() => import('./lazy-tool-result'));
const toolEffectNoticeLoader = createLazyLoader<ToolEffectNoticeModule>(() => import('./renderers/tool-effect-notice'));
const activityBlockLoader = createLazyLoader<ActivityBlockModule>(() => import('./renderers/activity-block'));
const usageRecoveryLoader = createLazyLoader<UsageRecoveryModule>(() => import('./renderers/usage-recovery-notice'));
const systemNoteBlocksLoader = createLazyLoader<SystemNoteBlocksModule>(() => import('./renderers/system-note-blocks'));
const mediaBlocksLoader = createLazyLoader<MediaBlocksModule>(() => import('./renderers/media-blocks'));
const workflowBlocksLoader = createLazyLoader<WorkflowBlocksModule>(() => import('./renderers/workflow-blocks'));
const goalRecoveryLoader = createLazyLoader<GoalRecoveryModule>(() => import('./renderers/goal-recovery-notice'));
const planBlocksLoader = createLazyLoader<PlanBlocksModule>(() => import('./renderers/plan-blocks'));
const coordinatorReportLoader = createLazyLoader<CoordinatorReportModule>(() => import('./renderers/coordinator-report-block'));
const machineBriefLoader = createLazyLoader<MachineBriefModule>(() => import('./renderers/machine-brief-block'));

function isMachineBriefTurn(turn: { actor?: string; metadata?: { origin?: { initiator?: string } } } | undefined): boolean {
  return turn?.actor === 'virtual_user' && turn.metadata?.origin?.initiator === 'brain';
}

export function createLazyClassicConversationRenderers(
  ports: ClassicConversationRendererPorts,
): Pick<
  ConversationSurfaceRenderers,
  'renderTurnAvatar' | 'renderBlock' | 'renderTurnHeader' | 'renderTurnActions'
    | 'renderTurnFooter' | 'renderTurnContextRail' | 'renderLaneHeader'
    | 'renderQueueItem' | 'disposeBlock'
> {
  const nodeEpochs = new WeakMap<HTMLElement, number>();
  const bumpEpoch = (node: HTMLElement): number => {
    const next = (nodeEpochs.get(node) ?? 0) + 1;
    nodeEpochs.set(node, next);
    return next;
  };
  const runLazy = <T>(
    node: HTMLElement,
    loader: ReturnType<typeof createLazyLoader<T>>,
    apply: (mod: T) => void,
  ): void => {
    const ready = loader.get();
    if (ready) {
      apply(ready);
      return;
    }
    const epoch = bumpEpoch(node);
    void loader.load().then((mod) => {
      if (nodeEpochs.get(node) !== epoch || !node.isConnected) return;
      apply(mod);
    }).catch((error: unknown) => {
      console.warn('[ConversationRenderers] lazy block renderer failed:', error);
    });
  };

  return {
    disposeBlock(node) {
      bumpEpoch(node);
      usageRecoveryLoader.get()?.disposeUsageRecoveryNotice(node);
      goalRecoveryLoader.get()?.disposeGoalRecoveryNotice(node);
      toolEffectNoticeLoader.get()?.disposeToolEffectNotice(node);
      const body = node.querySelector<HTMLElement>('.md-content');
      if (body) disposeRichMarkdownIfLoaded(body);
      node.querySelectorAll<HTMLElement>('[data-tool-rich-response]').forEach(disposeRichResponseIfLoaded);
      lazyToolResultLoader.get()?.disposeLazyToolResult(node);
      toolBlocksLoader.get()?.disposeToolBody(node);
      disposeThinkingBody(node);
    },
    renderTurnAvatar(node, turn) {
      renderClassicTurnAvatar(node, turn, ports);
    },
    renderBlock(node, block, context) {
      bumpEpoch(node);
      if (block.kind !== 'activity-event') usageRecoveryLoader.get()?.disposeUsageRecoveryNotice(node);
      if (block.kind !== 'autopilot-run-notice' || block.value.reason !== 'worker_lost') {
        goalRecoveryLoader.get()?.disposeGoalRecoveryNotice(node);
      }
      if (block.kind !== 'tool' && block.kind !== 'program') {
        toolEffectNoticeLoader.get()?.disposeToolEffectNotice(node);
        lazyToolResultLoader.get()?.disposeLazyToolResult(node);
        toolBlocksLoader.get()?.disposeToolBody(node);
      }
      if (block.kind !== 'thinking') disposeThinkingBody(node);

      if (block.kind === 'text' && isMachineBriefTurn(context.turn)) {
        runLazy(node, machineBriefLoader, (mod) => mod.renderMachineBriefBlock(node, block, ports, context.turn));
      } else if (block.kind === 'text') {
        renderTextBlock(node, block, ports, context.turn);
      } else if (block.kind === 'thinking') {
        renderThinkingBlock(node, block, ports);
      } else if (block.kind === 'tool') {
        runLazy(node, toolBlocksLoader, (mod) => mod.renderToolBlock(node, block, context.turn, ports));
      } else if (block.kind === 'program') {
        runLazy(node, toolBlocksLoader, (mod) => mod.renderProgramBlock(node, block, context.turn, ports));
      } else if (block.kind === 'attachments') {
        runLazy(node, mediaBlocksLoader, (mod) => mod.renderAttachmentsBlock(node, block, ports));
      } else if (block.kind === 'injections') {
        runLazy(node, toolBlocksLoader, (mod) => mod.renderInjectionBlock(node, block, context.turn, ports));
      } else if (block.kind === 'system-note') {
        runLazy(node, systemNoteBlocksLoader, (mod) => mod.renderSystemNoteBlock(node, block, ports));
      } else if (block.kind === 'system-note-group') {
        runLazy(node, systemNoteBlocksLoader, (mod) => mod.renderSystemNoteGroupBlock(node, block, ports));
      } else if (block.kind === 'file-changes') {
        renderFileChangesBlock(node, block, context.turn, ports);
      } else if (block.kind === 'provenance') {
        renderProvenanceBlock(node, block, context.turn, ports);
      } else if (block.kind === 'origin') {
        renderOriginBlock(node, block, ports);
      } else if (block.kind === 'context') {
        renderContextBlock(node, block, ports);
      } else if (block.kind === 'compaction') {
        renderCompactionBlock(node, block, ports);
      } else if (block.kind === 'rolled-back') {
        renderRolledBackBlock(node, block, ports);
      } else if (block.kind === 'image-generation') {
        runLazy(node, mediaBlocksLoader, (mod) => mod.renderImageGenerationBlock(node, block, ports));
      } else if (block.kind === 'proposed-plan') {
        runLazy(node, planBlocksLoader, (mod) => mod.renderProposedPlanBlock(node, block, ports));
      } else if (block.kind === 'plan-execution') {
        runLazy(node, planBlocksLoader, (mod) => mod.renderPlanExecutionBlock(node, block, ports));
      } else if (block.kind === 'autopilot-run-notice') {
        runLazy(node, workflowBlocksLoader, (mod) => mod.renderAutopilotRunNoticeBlock(node, block, ports));
      } else if (block.kind === 'activity-event') {
        runLazy(node, activityBlockLoader, (mod) => mod.renderActivityEventBlock(node, block, ports, context.turn));
      } else if (block.kind === 'activity-event-group') {
        runLazy(node, activityBlockLoader, (mod) => mod.renderActivityEventGroupBlock(node, block, ports, context.turn));
      } else if (block.kind === 'queue-status') {
        runLazy(node, workflowBlocksLoader, (mod) => mod.renderQueueStatusBlock(node, block, ports));
      } else if (block.kind === 'live-status') {
        renderLiveStatusBlock(node, block, ports, context.turn);
      } else if (block.kind === 'coordinator-report') {
        runLazy(node, coordinatorReportLoader, (mod) => mod.renderCoordinatorReportBlock(node, block, ports));
      } else {
        const unknownBlock: never = block;
        void unknownBlock;
        node.textContent = '';
      }
    },
    renderTurnHeader(node, turn) {
      renderTurnHeader(node, turn, ports);
    },
    renderTurnActions(node, turn) {
      renderTurnActions(node, turn, ports);
    },
    renderTurnFooter(node, turn) {
      renderTurnFooter(node, turn, ports);
    },
    renderTurnContextRail(node, block) {
      renderContextRail(node, block, ports);
    },
    renderLaneHeader(node, lane) {
      runLazy(node, workflowBlocksLoader, (mod) => mod.renderBranchLaneHeader(node, lane, ports));
    },
    renderQueueItem(node, item, _conversationId, context) {
      runLazy(node, workflowBlocksLoader, (mod) => mod.renderNativeQueueItem(node, item, ports, context));
    },
  };
}
