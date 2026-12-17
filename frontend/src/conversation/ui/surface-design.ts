/** Default conversation appearance: composes `surface-design-core` with the
 * synchronous text-safe fallback renderers. No synchronization, scheduling or
 * window policy. */
import type { ConversationSurfaceOptions } from './surface-contracts';
import type { ConversationSurfaceDesign } from './surface-design-contracts';
import {
  createConversationSurfaceDesignCore,
  type ConversationSurfaceDefaultRenderers,
} from './surface-design-core';
import {
  renderDefaultBlock, renderDefaultTurnAvatar, renderDefaultTurnHeader,
  renderDefaultTurnActions, renderDefaultTurnFooter, renderDefaultTurnContextRail,
  renderDefaultPlanDecision, renderDefaultLaneHeader, renderDefaultQueueItem,
} from './surface-default-renderers';

const DEFAULT_SURFACE_RENDERERS: ConversationSurfaceDefaultRenderers = {
  renderBlock: renderDefaultBlock,
  renderTurnAvatar: renderDefaultTurnAvatar,
  renderTurnHeader: renderDefaultTurnHeader,
  renderTurnActions: renderDefaultTurnActions,
  renderTurnFooter: renderDefaultTurnFooter,
  renderTurnContextRail: renderDefaultTurnContextRail,
  renderPlanDecision: renderDefaultPlanDecision,
  renderLaneHeader: renderDefaultLaneHeader,
  renderQueueItem: renderDefaultQueueItem,
};

export function createConversationSurfaceDesign(options: ConversationSurfaceOptions): ConversationSurfaceDesign {
  return createConversationSurfaceDesignCore(options, DEFAULT_SURFACE_RENDERERS);
}
