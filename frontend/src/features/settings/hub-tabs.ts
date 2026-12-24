/**
 * Consolidated Settings hub destinations and segmented sub-tab navigation.
 *
 * Problem: 20 flat tabs across 4 groups fragmented related domains (Models were
 * split across 4 tabs in 2 groups: Model Selection, Providers, Models, OAuth).
 * Decision: consolidate the primary Settings rail into 8 clear destinations
 * (plus maintainer-only `experiments`) and render an accessible segmented
 * sub-tab bar inside `#settingsHubSubtabs` for multi-panel hubs while keeping
 * every existing `#settingsTab_<panel>` DOM id and deep-link id intact.
 */
import { t, type I18nKey } from '../../i18n';

export interface SettingsSubTabMeta {
  readonly hub: string;
  readonly i18n?: I18nKey;
  readonly literal?: string;
}

/** Single source of truth for sub-tab -> parent hub mapping and localized labels.
 * Read statically by scripts/gen_ui_nav_targets.mjs via extractRegistry. */
export const SETTINGS_SUBTAB_META: Readonly<Record<string, SettingsSubTabMeta>> = Object.freeze({
  'api': { hub: 'models-hub', i18n: 'settings.tabProviders' },
  'models': { hub: 'models-hub', i18n: 'settings.tabModels' },
  'preset': { hub: 'models-hub', i18n: 'settings.tabModelSelection' },
  'oauth': { hub: 'models-hub', i18n: 'settings.tabOAuth' },
  'access': { hub: 'capabilities', i18n: 'settings.tabAccess' },
  'search': { hub: 'capabilities', i18n: 'settings.tabSearch' },
  'translate': { hub: 'capabilities', i18n: 'settings.tabTranslate' },
  'speech': { hub: 'capabilities', i18n: 'settings.tabSpeech' },
  'mcp': { hub: 'extensions', literal: 'MCP' },
  'skills': { hub: 'extensions', i18n: 'settings.tabSkills' },
  'tools': { hub: 'extensions', i18n: 'settings.tabTools' },
  'integrations': { hub: 'extensions', i18n: 'settings.tabIntegrations' },
  'clients': { hub: 'connections', i18n: 'settings.tabClients' },
  'network': { hub: 'connections', i18n: 'settings.tabNetwork' },
  'devices': { hub: 'connections', i18n: 'settings.tabDevices' },
  'database': { hub: 'system', i18n: 'settings.tabDatabase' },
  'advanced': { hub: 'system', i18n: 'settings.tabAdvanced' },
  'edition': { hub: 'system', i18n: 'settings.tabEdition' },
});

export interface SettingsHubSpec {
  readonly id: string;
  readonly subTabs: readonly string[];
}

export const SETTINGS_HUBS: readonly SettingsHubSpec[] = Object.freeze([
  { id: 'models-hub', subTabs: ['api', 'models', 'preset', 'oauth'] },
  { id: 'capabilities', subTabs: ['access', 'search', 'translate', 'speech'] },
  { id: 'extensions', subTabs: ['mcp', 'skills', 'tools', 'integrations'] },
  { id: 'connections', subTabs: ['clients', 'network', 'devices'] },
  { id: 'system', subTabs: ['database', 'advanced', 'edition'] },
]);

const HUB_BY_ID = new Map(SETTINGS_HUBS.map((hub) => [hub.id, hub] as const));
const lastSubTabByHub = new Map<string, string>();
let activeHubState: { hub: SettingsHubSpec | null; panelTab: string } = { hub: null, panelTab: 'general' };

export function resolveSettingsHub(requestedId: string): {
  navTab: string;
  panelTab: string;
  hub: SettingsHubSpec | null;
} {
  const directHub = HUB_BY_ID.get(requestedId);
  if (directHub) {
    const remembered = lastSubTabByHub.get(directHub.id);
    const panelTab = remembered && directHub.subTabs.includes(remembered)
      ? remembered
      : directHub.subTabs[0];
    lastSubTabByHub.set(directHub.id, panelTab);
    activeHubState = { hub: directHub, panelTab };
    return { navTab: directHub.id, panelTab, hub: directHub };
  }
  const subMeta = SETTINGS_SUBTAB_META[requestedId];
  if (subMeta) {
    const hub = HUB_BY_ID.get(subMeta.hub) ?? null;
    if (hub) lastSubTabByHub.set(hub.id, requestedId);
    activeHubState = { hub, panelTab: requestedId };
    return { navTab: subMeta.hub, panelTab: requestedId, hub };
  }
  activeHubState = { hub: null, panelTab: requestedId };
  return { navTab: requestedId, panelTab: requestedId, hub: null };
}

function subTabLabel(subId: string): string {
  const meta = SETTINGS_SUBTAB_META[subId];
  if (!meta) return subId;
  if (meta.i18n) return t(meta.i18n, {} as never);
  return meta.literal ?? subId;
}

export function syncSettingsHubSubtabs(
  hub: SettingsHubSpec | null,
  activePanelTab: string,
  onSelect: (subTabId: string) => void,
  doc: Document = document,
): void {
  const host = doc.getElementById('settingsHubSubtabs');
  if (!host) return;
  if (!hub) {
    host.hidden = true;
    host.replaceChildren();
    return;
  }
  host.hidden = false;
  const frag = doc.createDocumentFragment();
  hub.subTabs.forEach((subId, idx) => {
    const selected = subId === activePanelTab;
    const btn = doc.createElement('button');
    btn.type = 'button';
    btn.className = 'settings-hub-subtab' + (selected ? ' active' : '');
    btn.setAttribute('role', 'tab');
    btn.setAttribute('aria-selected', selected ? 'true' : 'false');
    btn.tabIndex = selected ? 0 : -1;
    btn.dataset.subtab = subId;
    btn.textContent = subTabLabel(subId);
    btn.addEventListener('click', () => onSelect(subId));
    btn.addEventListener('keydown', (event) => {
      let nextIdx = -1;
      if (event.key === 'ArrowRight') nextIdx = (idx + 1) % hub.subTabs.length;
      else if (event.key === 'ArrowLeft') nextIdx = (idx - 1 + hub.subTabs.length) % hub.subTabs.length;
      else if (event.key === 'Home') nextIdx = 0;
      else if (event.key === 'End') nextIdx = hub.subTabs.length - 1;
      if (nextIdx >= 0) {
        event.preventDefault();
        const nextId = hub.subTabs[nextIdx];
        onSelect(nextId);
        const nextBtn = host.querySelector<HTMLButtonElement>(`[data-subtab="${nextId}"]`);
        nextBtn?.focus();
      }
    });
    frag.append(btn);
  });
  host.replaceChildren(frag);
}

export function repaintActiveHubSubtabs(
  onSelect: (subTabId: string) => void,
  doc: Document = document,
): void {
  syncSettingsHubSubtabs(activeHubState.hub, activeHubState.panelTab, onSelect, doc);
}
