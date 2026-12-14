/**
 * Demand-loaded entry point for coordination tool-card presenters.
 * Startup bundles import this module so the 39 KiB `coordination.ts` presenter
 * table is fetched only on the first coordination tool round, then repaints
 * subscribed cards via `refresh()`.
 */
import type { ToolPresentationPorts, ToolPresenter } from './contracts';
import {
  createToolCardPresentationCore,
  handleToolCardClick,
  mountToolResourceOfferFields,
  type ToolCardChrome,
  type ToolCardPresentation,
} from './core';

export { handleToolCardClick, mountToolResourceOfferFields };
export type { ToolCardChrome, ToolCardPresentation, ToolPresentationPorts };

const COORDINATION_TOOL_NAMES = new Set<string>([
  'delegate_project_work',
  'update_task_progress',
  'review_project_work',
  'poll',
  'get_project_assignment',
  'report_to_user',
  'finish_project_request',
  'cancel_project_work',
  'control_conversation',
  'send_project_message',
  'get_project_messages',
  'consider_project_message',
  'get_project_workers',
  'await_project_workers',
  'request_user_decision',
  'get_conversation_status',
  'create_conversation',
  'dispatch_project_assignment',
]);

let loadedCoordination: Readonly<Record<string, ToolPresenter>> | null = null;
let loadingCoordination: Promise<Readonly<Record<string, ToolPresenter>>> | null = null;
const pendingCallbacks = new Set<() => void>();

function ensureCoordinationLoaded(onReady: () => void): void {
  if (loadedCoordination) return;
  pendingCallbacks.add(onReady);
  if (loadingCoordination) return;
  const pending = import('./coordination').then((mod) => {
    loadedCoordination = mod.COORDINATION_TOOL_PRESENTERS;
    const callbacks = Array.from(pendingCallbacks);
    pendingCallbacks.clear();
    for (const cb of callbacks) cb();
    return loadedCoordination;
  }).catch((error: unknown) => {
    if (loadingCoordination === pending) loadingCoordination = null;
    pendingCallbacks.clear();
    throw error;
  });
  loadingCoordination = pending;
  void pending.catch(() => undefined);
}

export function createLazyToolCardPresentation(ports: ToolPresentationPorts): ToolCardPresentation {
  return createToolCardPresentationCore(ports, (name, onReady) => {
    if (!COORDINATION_TOOL_NAMES.has(name)) return null;
    if (loadedCoordination) {
      return Object.prototype.hasOwnProperty.call(loadedCoordination, name)
        ? loadedCoordination[name] : null;
    }
    ensureCoordinationLoaded(onReady);
    return null;
  });
}
