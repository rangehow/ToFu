/**
 * Startup-slim conversation block renderer facade for the live browser shell.
 * Keeps core first-paint block renderers (text, thinking, chrome)
 * synchronous while dynamically loading secondary block families (origin/context,
 * live-status, tool/program, activity, system notes, change receipts, compaction,
 * media/image-gen, workflow/queue, plan blocks, coordinator report, machine brief)
 * on first use.
 *
 * `classic-conversation-renderers.ts` stays 100% synchronous for direct unit
 * and golden-rendering specs.
 */
import { disposeRichResponseIfLoaded } from '../../rich-response/detect';
import type { ConversationSurfaceRenderers } from './surface-contracts';
import type { ClassicConversationRendererPorts } from './renderers/ports';
import { syncTurnContextRailVisibility } from './surface-turn-renderer';
import {
  renderTextBlock,
  disposeRichMarkdown,
  disposeThinkingBody,
  renderThinkingBlock,
} from './renderers/text-blocks';
import {
  renderClassicTurnAvatar,
  renderTurnHeader,
  renderTurnActions,
  renderTurnFooter,
} from './renderers/turn-chrome';
import { classifyInternalWakeTurn } from '../presentation/lead-signal-classification';

type ToolBlocksModule = typeof import('./renderers/tool-blocks');
type ContextBlocksModule = typeof import('./renderers/context-blocks');
type LiveStatusBlockModule = typeof import('./renderers/live-status-block');
type ActivityBlockModule = typeof import('./renderers/activity-block');
type SystemNoteBlocksModule = typeof import('./renderers/system-note-blocks');
type MediaBlocksModule = typeof import('./renderers/media-blocks');
type WorkflowBlocksModule = typeof import('./renderers/workflow-blocks');
type PlanBlocksModule = typeof import('./renderers/plan-blocks');
type CoordinatorReportModule = typeof import('./renderers/coordinator-report-block');
type MachineBriefModule = typeof import('./renderers/machine-brief-block');
type CompactionBlockModule = typeof import('./renderers/compaction-block');
type SessionBoundaryBlockModule = typeof import('./renderers/session-boundary-block');
type ChangeReceiptBlocksModule = typeof import('./renderers/change-receipt-blocks');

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

// Each family exposes its own teardown. Only the loader used to paint it
// can synchronously release mounted work without starting another import.
const toolBlocksLoader = createLazyLoader<ToolBlocksModule>(() => import('./renderers/tool-blocks'));
const contextBlocksLoader = createLazyLoader<ContextBlocksModule>(() => import('./renderers/context-blocks'));
const liveStatusBlockLoader = createLazyLoader<LiveStatusBlockModule>(() => import('./renderers/live-status-block'));
const activityBlockLoader = createLazyLoader<ActivityBlockModule>(() => import('./renderers/activity-block'));
const systemNoteBlocksLoader = createLazyLoader<SystemNoteBlocksModule>(() => import('./renderers/system-note-blocks'));
const mediaBlocksLoader = createLazyLoader<MediaBlocksModule>(() => import('./renderers/media-blocks'));
const workflowBlocksLoader = createLazyLoader<WorkflowBlocksModule>(() => import('./renderers/workflow-blocks'));
const planBlocksLoader = createLazyLoader<PlanBlocksModule>(() => import('./renderers/plan-blocks'));
const coordinatorReportLoader = createLazyLoader<CoordinatorReportModule>(() => import('./renderers/coordinator-report-block'));
const machineBriefLoader = createLazyLoader<MachineBriefModule>(() => import('./renderers/machine-brief-block'));
const compactionBlockLoader = createLazyLoader<CompactionBlockModule>(() => import('./renderers/compaction-block'));
const sessionBoundaryBlockLoader = createLazyLoader<SessionBoundaryBlockModule>(() => import('./renderers/session-boundary-block'));
const changeReceiptBlocksLoader = createLazyLoader<ChangeReceiptBlocksModule>(() => import('./renderers/change-receipt-blocks'));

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

  const loadProvenancePorts = ports.loadProvenancePorts;
  const provenancePortsLoader = loadProvenancePorts
    ? createLazyLoader<ClassicConversationRendererPorts>(() => (
      loadProvenancePorts().then((loaded) => ({ ...ports, ...loaded }))
    ))
    : null;
  const runLazyWithProvenance = <T>(
    node: HTMLElement,
    loader: ReturnType<typeof createLazyLoader<T>>,
    apply: (mod: T, resolvedPorts: ClassicConversationRendererPorts) => void,
  ): void => {
    if (!provenancePortsLoader) {
      runLazy(node, loader, (mod) => apply(mod, ports));
      return;
    }
    const readyMod = loader.get();
    const readyPorts = provenancePortsLoader.get();
    if (readyMod && readyPorts) {
      apply(readyMod, readyPorts);
      return;
    }
    const epoch = bumpEpoch(node);
    void Promise.all([loader.load(), provenancePortsLoader.load()]).then(([mod, resolvedPorts]) => {
      if (nodeEpochs.get(node) !== epoch || !node.isConnected) return;
      apply(mod, resolvedPorts);
    }).catch((error: unknown) => {
      console.warn('[ConversationRenderers] lazy block renderer failed:', error);
    });
  };

  return {
    disposeBlock(node) {
      liveStatusBlockLoader.get()?.disposeLiveStatusAnimation(node);
      bumpEpoch(node);
      activityBlockLoader.get()?.disposeUsageRecoveryNotice(node);
      workflowBlocksLoader.get()?.disposeGoalRecoveryNotice(node);
      const body = node.querySelector<HTMLElement>('.md-content');
      if (body) disposeRichMarkdown(body);
      node.querySelectorAll<HTMLElement>('[data-tool-rich-response]').forEach(disposeRichResponseIfLoaded);
      toolBlocksLoader.get()?.disposeToolBlock(node);
      disposeThinkingBody(node);
    },
    renderTurnAvatar(node, turn) {
      renderClassicTurnAvatar(node, turn, ports);
    },
    renderBlock(node, block, context) {
      bumpEpoch(node);
      if (block.kind !== 'live-status') liveStatusBlockLoader.get()?.disposeLiveStatusAnimation(node);
      if (block.kind !== 'activity-event') activityBlockLoader.get()?.disposeUsageRecoveryNotice(node);
      if (block.kind !== 'autopilot-run-notice' || block.value.reason !== 'worker_lost') {
        workflowBlocksLoader.get()?.disposeGoalRecoveryNotice(node);
      }
      if (block.kind !== 'tool' && block.kind !== 'program') {
        toolBlocksLoader.get()?.disposeToolBlock(node);
      }
      if (block.kind !== 'thinking') disposeThinkingBody(node);

      if (block.kind === 'text' && classifyInternalWakeTurn(context.turn) !== null) {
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
        runLazyWithProvenance(node, systemNoteBlocksLoader, (mod, resolvedPorts) => mod.renderSystemNoteBlock(node, block, resolvedPorts));
      } else if (block.kind === 'system-note-group') {
        runLazyWithProvenance(node, systemNoteBlocksLoader, (mod, resolvedPorts) => mod.renderSystemNoteGroupBlock(node, block, resolvedPorts));
      } else if (block.kind === 'file-changes') {
        runLazy(node, changeReceiptBlocksLoader, (mod) => mod.renderFileChangesBlock(node, block, context.turn, ports));
      } else if (block.kind === 'provenance') {
        runLazyWithProvenance(node, changeReceiptBlocksLoader, (mod, resolvedPorts) => mod.renderProvenanceBlock(node, block, context.turn, resolvedPorts));
      } else if (block.kind === 'origin') {
        runLazy(node, contextBlocksLoader, (mod) => mod.renderOriginBlock(node, block, ports));
      } else if (block.kind === 'context') {
        node.className = 'conversation-block conversation-block--context';
        node.hidden = true;
        runLazy(node, contextBlocksLoader, (mod) => mod.renderContextBlock(node, block, ports));
      } else if (block.kind === 'compaction') {
        runLazy(node, compactionBlockLoader, (mod) => mod.renderCompactionBlock(node, block, ports));
      } else if (block.kind === 'session-boundary') {
        runLazy(node, sessionBoundaryBlockLoader, (mod) => mod.renderSessionBoundaryBlock(node, block, ports, context.lane));
      } else if (block.kind === 'rolled-back') {
        runLazy(node, changeReceiptBlocksLoader, (mod) => mod.renderRolledBackBlock(node, block, ports));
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
        runLazy(node, liveStatusBlockLoader, (mod) => mod.renderLiveStatusBlock(node, block, ports, context.turn));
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
      if (!block) {
        bumpEpoch(node);
        node.className = 'conversation-turn-context-rail turn-ctx';
        node.replaceChildren();
        node.hidden = true;
        const rail = node.closest<HTMLElement>('[data-conversation-part="turn-context-rail"]');
        if (rail) syncTurnContextRailVisibility(rail);
        return;
      }
      node.className = 'conversation-turn-context-rail turn-ctx';
      node.hidden = true;
      runLazy(node, contextBlocksLoader, (mod) => {
        mod.renderContextRail(node, block, ports);
        const rail = node.closest<HTMLElement>('[data-conversation-part="turn-context-rail"]');
        if (rail) syncTurnContextRailVisibility(rail);
      });
    },
    renderLaneHeader(node, lane) {
      runLazy(node, workflowBlocksLoader, (mod) => mod.renderBranchLaneHeader(node, lane, ports));
    },
    renderQueueItem(node, item, _conversationId, context) {
      runLazy(node, workflowBlocksLoader, (mod) => mod.renderNativeQueueItem(node, item, ports, context));
    },
  };
}
