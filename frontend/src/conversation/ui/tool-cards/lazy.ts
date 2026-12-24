/**
 * Demand-loaded entry point for registered tool-card presenters.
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

type Presenters = Readonly<Record<string, ToolPresenter>>;

function lazyPresenters(load: () => Promise<Presenters>) {
  let loaded: Presenters | undefined;
  let loading = false;
  const pending = new Set<() => void>();
  return (name: string, onReady: () => void): ToolPresenter | null => {
    if (loaded) return Object.prototype.hasOwnProperty.call(loaded, name) ? loaded[name] : null;
    pending.add(onReady);
    if (!loading) {
      loading = true;
      void load().then((presenters) => {
        loaded = presenters;
        const callbacks = Array.from(pending);
        pending.clear();
        for (const cb of callbacks) cb();
      }).catch(() => {
        loading = false;
        pending.clear();
      });
    }
    return null;
  };
}

const coordination = lazyPresenters(async () => (await import('./coordination')).COORDINATION_TOOL_PRESENTERS);
const paper = lazyPresenters(async () => ({ research_document: (await import('./paper')).PAPER_PROGRESS }));

export function createLazyToolCardPresentation(ports: ToolPresentationPorts): ToolCardPresentation {
  return createToolCardPresentationCore(ports, (name, onReady) => {
    if (name === 'research_document') return paper(name, onReady);
    return COORDINATION_TOOL_NAMES.has(name) ? coordination(name, onReady) : null;
  });
}
