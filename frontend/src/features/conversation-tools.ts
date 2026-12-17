/** Demand-loaded conversation tools manager popover entry. */
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { featureRegistry, getFeatureBinding } from '../feature-registry';
import { t } from '../i18n';
import type { ToolInventorySnapshot } from './settings/tools-inventory';
import {
  createConversationToolsController,
  type ObservedConversationTool,
  type SelectableToolProfile,
  type ToolProfile,
} from './conversation-tools/controller';
import '../styles/application/38-conversation-tools.css';

const GATEWAY_TOOLS = new Set(['search_tools', 'execute', 'execute_tools', 'execute_program']);

function collectObservedConversationTools(): readonly ObservedConversationTool[] {
  const getId = getFeatureBinding('_getActiveConvId');
  const convId = typeof getId === 'function' ? String(getId() || '') : '';
  const turnStore = getFeatureBinding('ConversationTurnStore') as {
    getSnapshot?: (id: string) => { turns?: Array<{ projection?: { toolRounds?: Array<{ toolName?: string; results?: Array<{ type?: string; toolName?: string; namespace?: string }> }> } }> } | null;
  } | undefined;
  const snapshot = convId && turnStore?.getSnapshot ? turnStore.getSnapshot(convId) : null;
  const turns = Array.isArray(snapshot?.turns) ? snapshot.turns : [];
  const seen = new Map<string, ObservedConversationTool>();
  const record = (name: unknown, source: 'called' | 'discovered', namespace = ''): void => {
    const clean = String(name || '').trim();
    if (!clean || GATEWAY_TOOLS.has(clean)) return;
    const prev = seen.get(clean);
    if (!prev) {
      seen.set(clean, { name: clean, source, namespace });
    } else if (source === 'called' && prev.source !== 'called') {
      seen.set(clean, { name: clean, source: 'called', namespace: prev.namespace || namespace });
    }
  };
  for (const turn of turns) {
    const rounds = Array.isArray(turn?.projection?.toolRounds) ? turn.projection.toolRounds : [];
    for (const round of rounds) {
      if (!round || typeof round !== 'object') continue;
      record(round.toolName, 'called');
      if (Array.isArray(round.results)) {
        for (const item of round.results) {
          if (item && item.type === 'tool_catalog_match' && item.toolName) {
            record(item.toolName, 'discovered', item.namespace || '');
          }
        }
      }
    }
  }
  return Array.from(seen.values());
}

const listeners = new Set<(rules: readonly string[]) => void>();
const profileListeners = new Set<(profile: ToolProfile) => void>();
function normalizeToolProfile(raw: unknown): ToolProfile {
  const clean = typeof raw === 'string' ? raw.trim().toLowerCase() : '';
  if (clean === 'minimal' || clean === 'minimal_coding' || clean === 'minimal-coding') return 'minimal';
  if (clean === 'coding' || clean === 'coding_with_search' || clean === 'coding-with-search') return 'coding';
  return 'full';
}
Object.assign(featureRegistry, {
  _onConversationDisabledToolsChanged: (rules: readonly string[]) => {
    for (const cb of [...listeners]) {
      try { cb(rules); } catch { /* Listener failure cannot block composer updates. */ }
    }
  },
  _onConversationToolProfileChanged: (profile: unknown) => {
    const normalized = normalizeToolProfile(profile);
    for (const cb of [...profileListeners]) {
      try { cb(normalized); } catch { /* Listener failure cannot block composer updates. */ }
    }
  },
});

const controller = createConversationToolsController({
  document,
  translate: t,
  fetchInventory: async (signal?: AbortSignal) => {
    const api = getFeatureBinding('Api') as {
      tools?: { inventory(options?: { signal?: AbortSignal }): Promise<ToolInventorySnapshot | null> };
    } | undefined;
    if (!api?.tools) return null;
    return api.tools.inventory({ signal });
  },
  getDisabledTools: () => {
    const fn = getFeatureBinding('getConversationDisabledTools');
    return typeof fn === 'function' ? (fn() as readonly string[]) : [];
  },
  setToolDisabled: (rule: string, disable: boolean) => {
    const fn = getFeatureBinding('setConversationToolDisabled');
    return typeof fn === 'function' ? Boolean(fn(rule, disable)) : false;
  },
  restoreAll: () => {
    const fn = getFeatureBinding('restoreAllConversationTools');
    return typeof fn === 'function' ? Boolean(fn()) : false;
  },
  getObservedTools: () => collectObservedConversationTools(),
  onDisabledToolsChanged: (cb) => {
    listeners.add(cb);
    return () => { listeners.delete(cb); };
  },
  getToolProfile: () => {
    const fn = getFeatureBinding('getConversationToolProfile');
    return typeof fn === 'function' ? normalizeToolProfile(fn()) : 'full';
  },
  setToolProfile: (profile: SelectableToolProfile) => {
    const fn = getFeatureBinding('setConversationToolProfile');
    return typeof fn === 'function' ? Boolean(fn(profile)) : false;
  },
  onToolProfileChanged: (cb) => {
    profileListeners.add(cb);
    return () => { profileListeners.delete(cb); };
  },
});

Object.assign(featureRegistry, {
  toggleConvToolsPopover: (event?: Event | null, initialFilter?: string) =>
    controller.toggle(event, initialFilter),
  closeConvToolsPopover: () => controller.close(),
});

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('conversation-tools', name, args, stub);
}
