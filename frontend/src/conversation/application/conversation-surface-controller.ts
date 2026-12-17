/** Application controller binding authoritative TurnState to ConversationSurface
 * (wired with the default text-safe renderers).
 *
 * Responsibility: scheduling, presentation-local state, scroll preservation,
 * and typed intent forwarding live in `conversation-surface-controller-core.ts`.
 */
import { createConversationSurface } from '../ui/conversation-surface';
import {
  createConversationSurfaceControllerCore,
  type ConversationDocument,
  type ConversationSurfaceController,
  type ConversationSurfaceHost,
} from './conversation-surface-controller-core';

export type {
  ConversationDocument,
  ConversationSurfaceController,
  ConversationSurfaceHost,
};

/** Bind one lifecycle-scoped surface to the active conversation session. */
export function createConversationSurfaceController(
  host: ConversationSurfaceHost,
): ConversationSurfaceController {
  return createConversationSurfaceControllerCore(host, createConversationSurface);
}
