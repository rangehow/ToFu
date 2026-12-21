/** Declarative `lit-html` Unified Resource Hub surface.
 *
 * Mounts inside `#devicesPageContainer` (`#/resources` or `#/devices`) via
 * `defineSurface`, preserving focus/scroll across live push refreshes, driving
 * domestic & global cloud-drive/compute/knowledge/network CRUD + live probes,
 * unified file browsing, zero-config local discovery, and delegating native
 * Colab, Google Drive, Remote Access, device drawer, pairing wizard, observation,
 * and Settings jumps through explicit ports.
 */
import './surface.css';
import { t } from '../../i18n';
import { toast } from '../../ui';
import { defineSurface, type SurfaceHandle } from '../runtime';
import type { DevicesSnapshot, DevicesStore } from '../../features/devices/live';
import {
  projectHubFromDevicesSnapshot, type CustomResourceCreatePayload, type CustomResourcePatchPayload,
  type HubResourceItem, type ResourceCharterPatchPayload, type ResourceOpportunity,
} from '../../features/devices/hub-model';
import { clockTime } from '../../features/devices/dom';
import {
  consumePendingResourceHubIntent, RESOURCE_HUB_INTENT_EVENT, type ResourceHubIntent,
} from '../../features/devices/navigation';
import type { ResourceCatalogSelection } from '../../features/devices/resource_catalog';
import { openResourceConnectModal, type ResourceStoreTab } from './add-modal';
import { openResourceCredentialsModal } from './credentials-modal';
import { openDiscoverResourcesModal } from './discover-modal';
import { openCloudDriveBrowser } from './drive-browser';
import { openResourceInspector } from './inspector';
import {
  renderResourceHubView, type HubFilterCategory, type HubFilterStatus, type ResourceHubViewState,
} from './view';

export interface ResourceHubPorts {
  store: DevicesStore;
  backToChat(): void;
  openDevice(key: string): void;
  openColab?(): void;
  openGdrive?(): void;
  openRemoteAccess?(): void;
  openWizard(confirmNodeId: string | undefined, focusKey: string): void;
  openSettingsTab?(tab: string): void;
  observeNode?(nodeId: string, focusKey: string): void;
  askResources?(resource?: ResourceCatalogSelection): void;
}

interface InternalState {
  snapshot: DevicesSnapshot;
  category: HubFilterCategory;
  statusFilter: HubFilterStatus;
  query: string;
  probingIds: Set<string>;
  deletingIds: Set<string>;
  probingAll: boolean;
  atlasCollapsed: boolean | null;
  savingCharter: boolean;
  resettingHealth: boolean;
}

const resourceHubSurface = defineSurface<ResourceHubViewState, { actions: Parameters<typeof renderResourceHubView>[1] }>({
  id: 'resource-hub',
  owner: 'frontend/src/surfaces/resource-hub/index.ts',
  render: (model, ctx) => renderResourceHubView(model, ctx.actions),
});

export interface ResourceHubController {
  root: HTMLElement;
  focus(key: string): void;
  openConnectModal(editing?: HubResourceItem, initialFilter?: ResourceStoreTab): void;
  setCategory(category: HubFilterCategory): void;
  dispose(): void;
}

export function mountResourceHubSurface(host: HTMLElement, ports: ResourceHubPorts): ResourceHubController {
  const internal: InternalState = {
    snapshot: ports.store.snapshot(),
    category: 'all',
    statusFilter: 'all',
    query: '',
    probingIds: new Set(),
    deletingIds: new Set(),
    probingAll: false,
    atlasCollapsed: null,
    savingCharter: false,
    resettingHealth: false,
  };

  let closeModal: (() => void) | null = null;
  let closeInspector: (() => void) | null = null;
  let disposed = false;

  const customIdOf = (item: HubResourceItem): string => (
    typeof item.meta?.custom_id === 'string'
      ? item.meta.custom_id
      : item.id.replace(/^custom:/, '')
  );

  const buildModel = (): ResourceHubViewState => {
    const hub = projectHubFromDevicesSnapshot(internal.snapshot);
    const syncedLabel = internal.snapshot.disconnected
      ? t('devicesPage.hub.syncDisconnected')
      : internal.snapshot.syncedAt
        ? t('devicesPage.hub.syncedAt', { time: clockTime(internal.snapshot.syncedAt) })
        : t('devicesPage.pill.loading');
    return {
      hub,
      disconnected: internal.snapshot.disconnected,
      stale: internal.snapshot.staleSources.length > 0,
      syncedLabel,
      category: internal.category,
      statusFilter: internal.statusFilter,
      query: internal.query,
      probingIds: new Set(internal.probingIds),
      deletingIds: new Set(internal.deletingIds),
      probingAll: internal.probingAll,
      atlasCollapsed: internal.atlasCollapsed ?? ((hub.resilience?.length ?? 0) === 0),
      canManage: hub.can_manage || ports.store.client.createHubItem !== undefined,
      hasColabPort: typeof ports.openColab === 'function',
      hasRemoteAccessPort: typeof ports.openRemoteAccess === 'function',
      hasDiscoverPort: typeof ports.store.client.discoverHubResources === 'function',
      hasProbeAllPort: typeof ports.store.client.probeAllHubItems === 'function',
      hasCredentialsPort: typeof ports.store.client.listResourceCredentials === 'function'
        || typeof ports.store.client.createResourceCredential === 'function'
        || (hub.credentials?.length ?? 0) > 0,
      savingCharter: internal.savingCharter,
      resettingHealth: internal.resettingHealth,
    };
  };

  let handle: SurfaceHandle<ResourceHubViewState> | null = null;
  const repaint = () => {
    if (disposed || !handle) return;
    handle.update(buildModel());
  };

  const openConnectModal = (editing?: HubResourceItem, initialFilter?: ResourceStoreTab) => {
    if (disposed) return;
    closeModal?.();
    const hub = projectHubFromDevicesSnapshot(internal.snapshot);
    closeModal = openResourceConnectModal({
      presets: hub.presets,
      credentials: hub.credentials,
      editing,
      initialFilter,
      onCreate: async (payload: CustomResourceCreatePayload, probeAfter: boolean) => {
        if (!ports.store.client.createHubItem) {
          throw new Error(t('devicesPage.resources.unavailable'));
        }
        const created = await ports.store.client.createHubItem(payload);
        const createdId = customIdOf(created.item);
        if (probeAfter && createdId && ports.store.client.probeHubItem) {
          try {
            await ports.store.client.probeHubItem(createdId);
          } catch {
            // Probe failure is non-fatal; item is still registered.
          }
        }
        await ports.store.refresh();
      },
      onUpdate: async (id: string, payload: CustomResourcePatchPayload, probeAfter: boolean) => {
        if (!ports.store.client.updateHubItem) {
          throw new Error(t('devicesPage.resources.unavailable'));
        }
        await ports.store.client.updateHubItem(id, payload);
        if (probeAfter && ports.store.client.probeHubItem) {
          try {
            await ports.store.client.probeHubItem(id);
          } catch {
            // Non-fatal
          }
        }
        await ports.store.refresh();
      },
      onOpenColab: ports.openColab,
      onOpenGdrive: ports.openGdrive,
      onOpenRemoteAccess: ports.openRemoteAccess,
      onOpenPairWizard: () => ports.openWizard(undefined, 'add'),
      onOpenNetworkSettings: () => ports.openSettingsTab?.('network'),
      onOpenSettingsTab: tab => ports.openSettingsTab?.(tab),
      onAskAgent: () => ports.askResources?.(),
      onClose: () => { closeModal = null; },
    });
  };

  const openDriveBrowser = (item: HubResourceItem) => {
    if (disposed) return;
    const customId = customIdOf(item);
    if (!customId) return;
    closeModal?.();
    closeModal = openCloudDriveBrowser({
      client: ports.store.client,
      item,
      customId,
      onUseInChat: prompt => {
        ports.askResources?.({
          id: item.id,
          name: item.name,
          customPrompt: prompt,
        });
      },
      onProbe: item.managed ? () => void actions.onProbeItem(item) : undefined,
      onEdit: item.managed ? () => actions.onEditItem(item) : undefined,
      onClose: () => { closeModal = null; },
    });
  };

  const openCredentialsModal = () => {
    if (disposed) return;
    closeModal?.();
    const hub = projectHubFromDevicesSnapshot(internal.snapshot);
    closeModal = openResourceCredentialsModal({
      credentials: hub.credentials ?? [],
      canManage: buildModel().canManage,
      onCreate: ports.store.client.createResourceCredential
        ? async payload => (await ports.store.client.createResourceCredential!(payload)).credential
        : undefined,
      onUpdate: ports.store.client.updateResourceCredential
        ? async (id, payload) => (await ports.store.client.updateResourceCredential!(id, payload)).credential
        : undefined,
      onDelete: ports.store.client.deleteResourceCredential
        ? async (id, force) => { await ports.store.client.deleteResourceCredential!(id, force); }
        : undefined,
      onOpenColab: ports.openColab,
      onOpenGdrive: ports.openGdrive,
      onChanged: async () => { await ports.store.refresh(); },
      onClose: () => { closeModal = null; },
    });
  };

  const openDiscoverModal = () => {
    if (disposed) return;
    closeModal?.();
    closeModal = openDiscoverResourcesModal({
      client: ports.store.client,
      canManage: buildModel().canManage,
      onRegister: async (payload: CustomResourceCreatePayload) => {
        if (!ports.store.client.createHubItem) {
          throw new Error(t('devicesPage.resources.unavailable'));
        }
        const created = await ports.store.client.createHubItem(payload);
        const createdId = customIdOf(created.item);
        if (createdId && ports.store.client.probeHubItem) {
          try {
            await ports.store.client.probeHubItem(createdId);
          } catch {
            // Non-fatal
          }
        }
        await ports.store.refresh();
      },
      onOpenConnect: () => openConnectModal(undefined, 'cn'),
      onClose: () => { closeModal = null; },
    });
  };

  const toggleItemEnabled = async (item: HubResourceItem) => {
    const id = customIdOf(item);
    if (!id || !ports.store.client.updateHubItem) return;
    const nextEnabled = item.enabled === false;
    try {
      await ports.store.client.updateHubItem(id, {
        enabled: nextEnabled,
        expected_version: item.version,
      });
      toast(t('devicesPage.hub.toggledToast', {
        name: item.name,
        state: nextEnabled ? t('devicesPage.hub.actionEnable') : t('devicesPage.hub.actionPause'),
      }), { variant: 'info' });
      await ports.store.refresh();
    } catch (err) {
      toast(err instanceof Error ? err.message : String(err), { variant: 'error' });
    }
  };

  const actions: Parameters<typeof renderResourceHubView>[1] = {
    onBack: () => ports.backToChat(),
    onRefresh: () => { void ports.store.refresh(); },
    onOpenConnect: () => openConnectModal(),
    onOpenCredentials: () => openCredentialsModal(),
    onOpenDiscover: () => openDiscoverModal(),
    onProbeAll: async () => {
      if (!ports.store.client.probeAllHubItems || internal.probingAll) return;
      internal.probingAll = true;
      repaint();
      try {
        const res = await ports.store.client.probeAllHubItems();
        toast(t('devicesPage.hub.probeAllToast', {
          probed: String(res.probed),
          online: String(res.online),
          attention: String(res.attention + res.offline),
        }), { variant: res.attention + res.offline > 0 ? 'warning' : 'success' });
        await ports.store.refresh();
      } catch (err) {
        toast(err instanceof Error ? err.message : String(err), { variant: 'error' });
      } finally {
        internal.probingAll = false;
        repaint();
      }
    },
    onToggleAtlas: () => {
      const current = internal.atlasCollapsed
        ?? ((projectHubFromDevicesSnapshot(internal.snapshot).resilience?.length ?? 0) === 0);
      internal.atlasCollapsed = !current;
      repaint();
    },
    onOpenRemoteAccess: () => ports.openRemoteAccess?.(),
    onOpenDefaults: () => ports.openSettingsTab?.('devices'),
    onSelectCategory: cat => {
      internal.category = cat;
      repaint();
    },
    onSelectStatus: st => {
      internal.statusFilter = st;
      repaint();
    },
    onQueryChange: q => {
      internal.query = q;
      repaint();
    },
    onProbeItem: async item => {
      const id = customIdOf(item);
      if (!id || !ports.store.client.probeHubItem || internal.probingIds.has(id)) return;
      internal.probingIds.add(id);
      repaint();
      try {
        const res = await ports.store.client.probeHubItem(id);
        toast(
          `${item.name} · ${res.probe.detail || res.probe.status}`,
          { variant: res.probe.status === 'online' ? 'success' : 'warning' },
        );
        await ports.store.refresh();
      } catch (err) {
        toast(err instanceof Error ? err.message : String(err), { variant: 'error' });
      } finally {
        internal.probingIds.delete(id);
        repaint();
      }
    },
    onEditItem: item => openConnectModal(item),
    onInspectItem: item => {
      if (disposed) return;
      closeInspector?.();
      closeInspector = openResourceInspector({
        item,
        canManage: buildModel().canManage,
        onBrowseDrive: item.action?.kind === 'browse_drive' ? () => openDriveBrowser(item) : undefined,
        onProbe: item.managed ? () => void actions.onProbeItem(item) : undefined,
        onToggleEnabled: item.managed ? () => void toggleItemEnabled(item) : undefined,
        onEdit: item.managed ? () => actions.onEditItem(item) : undefined,
        onDelete: item.managed ? () => void actions.onDeleteItem(item) : undefined,
        onAskChat: () => actions.onAskChat(item),
        onPrimaryAction: item.action ? () => actions.onPrimaryAction(item) : undefined,
        onClosed: () => { closeInspector = null; },
      });
    },
    onDeleteItem: async item => {
      const id = customIdOf(item);
      if (!id || !ports.store.client.deleteHubItem || internal.deletingIds.has(id)) return;
      internal.deletingIds.add(id);
      repaint();
      try {
        await ports.store.client.deleteHubItem(id);
        toast(t('devicesPage.hub.deletedToast', { name: item.name }), { variant: 'info' });
        await ports.store.refresh();
      } catch (err) {
        toast(err instanceof Error ? err.message : String(err), { variant: 'error' });
      } finally {
        internal.deletingIds.delete(id);
        repaint();
      }
    },
    onPrimaryAction: item => {
      const hint = item.action;
      if (!hint) return;
      if (hint.kind === 'browse_drive') {
        openDriveBrowser(item);
        return;
      }
      if (hint.kind === 'open_colab') {
        ports.openColab?.();
        return;
      }
      if (hint.kind === 'open_gdrive') {
        ports.openGdrive?.();
        return;
      }
      if (hint.kind === 'open_remote_access') {
        ports.openRemoteAccess?.();
        return;
      }
      if (hint.kind === 'open_device' && hint.target) {
        ports.openDevice(hint.target);
        return;
      }
      if (hint.kind === 'observe_node' && hint.target) {
        ports.observeNode?.(hint.target, `observe:${hint.target}`);
        return;
      }
      if (hint.kind === 'open_settings_tab' && hint.target) {
        ports.openSettingsTab?.(hint.target);
      }
    },
    onAskChat: item => {
      if (item.action?.kind === 'browse_drive') {
        ports.askResources?.({
          id: item.id,
          name: item.name,
          customPrompt: t('devicesPage.hub.browser.driveChatPrompt', {
            name: item.name,
            id: customIdOf(item),
          }),
        });
        return;
      }
      ports.askResources?.({
        id: item.id,
        name: item.name,
        ...(item.endpoint ? { address: item.endpoint } : item.mount_path ? { address: item.mount_path } : {}),
      });
    },
    onSaveCharter: async (patch: ResourceCharterPatchPayload) => {
      if (!ports.store.client.saveResourceCharter || internal.savingCharter) return;
      internal.savingCharter = true;
      repaint();
      try {
        await ports.store.client.saveResourceCharter(patch);
        await ports.store.refresh();
      } catch (err) {
        toast(err instanceof Error ? err.message : String(err), { variant: 'error' });
      } finally {
        internal.savingCharter = false;
        repaint();
      }
    },
    onResetSupplyHealth: async (supplyId?: string) => {
      if (!ports.store.client.resetSupplyHealth || internal.resettingHealth) return;
      internal.resettingHealth = true;
      repaint();
      try {
        const res = await ports.store.client.resetSupplyHealth(supplyId);
        toast(t('devicesPage.hub.resetCooldownsToast', { count: String(res.cleared) }), { variant: 'success' });
        await ports.store.refresh();
      } catch (err) {
        toast(err instanceof Error ? err.message : String(err), { variant: 'error' });
      } finally {
        internal.resettingHealth = false;
        repaint();
      }
    },
    onOpportunityAction: (opp: ResourceOpportunity) => {
      if (opp.action_kind === 'reset_supply_health') {
        void actions.onResetSupplyHealth?.();
      } else if (opp.action_kind === 'open_colab') {
        ports.openColab?.();
      } else if (opp.action_kind === 'open_gdrive') {
        ports.openGdrive?.();
      } else if (opp.action_kind === 'open_connect') {
        openConnectModal(
          undefined,
          opp.action_target === 'cn_drives' || opp.action_target === 'storage' ? 'cn' : 'all',
        );
      } else if (opp.action_kind === 'open_settings_tab' && opp.action_target) {
        ports.openSettingsTab?.(opp.action_target);
      }
    },
  };

  handle = resourceHubSurface.mount(host, buildModel(), { actions });

  const unsubscribe = ports.store.subscribe(snapshot => {
    internal.snapshot = snapshot;
    repaint();
  });

  const applyIntent = (detail: ResourceHubIntent) => {
    if (detail.category) {
      internal.category = detail.category;
      repaint();
    }
    if (detail.openRemote) ports.openRemoteAccess?.();
    else if (detail.openGdrive) ports.openGdrive?.();
    else if (detail.openAdd) openConnectModal();
  };

  const onIntent = (event: Event) => {
    const detail = (event as CustomEvent<ResourceHubIntent>).detail;
    if (!detail) return;
    consumePendingResourceHubIntent();
    applyIntent(detail);
  };
  const onLangChange = () => repaint();

  const onKeydown = (event: KeyboardEvent) => {
    if (disposed || closeModal || closeInspector) return;
    if (document.querySelector('dialog[open]')) return;
    const active = document.activeElement;
    if (event.key === '/' && !event.ctrlKey && !event.metaKey && !event.altKey) {
      if (
        active instanceof HTMLInputElement
        || active instanceof HTMLTextAreaElement
        || active instanceof HTMLSelectElement
        || (active instanceof HTMLElement && active.isContentEditable)
      ) {
        return;
      }
      const search = host.querySelector<HTMLInputElement>('[data-focus-key="hub-search"]');
      if (search) {
        event.preventDefault();
        search.focus();
      }
    } else if (
      event.key === 'Escape'
      && active instanceof HTMLInputElement
      && active.dataset.focusKey === 'hub-search'
      && internal.query
    ) {
      internal.query = '';
      repaint();
    }
  };

  window.addEventListener(RESOURCE_HUB_INTENT_EVENT, onIntent);
  window.addEventListener('tofu:language-change', onLangChange);
  window.addEventListener('keydown', onKeydown);

  const pendingIntent = consumePendingResourceHubIntent();
  if (pendingIntent) applyIntent(pendingIntent);

  return {
    root: host,
    focus(key: string) {
      const target = host.querySelector<HTMLElement>(`[data-focus-key="${CSS.escape(key)}"]`);
      (target ?? host.querySelector<HTMLElement>('[data-focus-key="back"]'))?.focus({ preventScroll: true });
    },
    openConnectModal,
    setCategory(category: HubFilterCategory) {
      internal.category = category;
      repaint();
    },
    dispose() {
      disposed = true;
      closeModal?.();
      closeModal = null;
      closeInspector?.();
      closeInspector = null;
      unsubscribe();
      window.removeEventListener(RESOURCE_HUB_INTENT_EVENT, onIntent);
      window.removeEventListener('tofu:language-change', onLangChange);
      window.removeEventListener('keydown', onKeydown);
      handle?.dispose();
      handle = null;
    },
  };
}
