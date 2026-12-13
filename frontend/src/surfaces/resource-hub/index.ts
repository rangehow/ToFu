/** Declarative `lit-html` Unified Resource Hub surface.
 *
 * Mounts inside `#devicesPageContainer` (`#/resources` or `#/devices`) via
 * `defineSurface`, preserving focus/scroll across live push refreshes, driving
 * custom cloud-drive/compute/network CRUD + live probes, and delegating native
 * Colab, device drawer, pairing wizard, observation, and Settings jumps through
 * explicit ports.
 */
import './surface.css';
import { t } from '../../i18n';
import { toast } from '../../ui';
import { defineSurface, type SurfaceHandle } from '../runtime';
import type { DevicesSnapshot, DevicesStore } from '../../features/devices/live';
import {
  projectHubFromDevicesSnapshot, type CustomResourceCreatePayload, type CustomResourcePatchPayload,
  type HubCategory, type HubResourceItem, type ResourceCharterPatchPayload, type ResourceOpportunity,
} from '../../features/devices/hub-model';
import { clockTime } from '../../features/devices/dom';
import {
  consumePendingResourceHubIntent, RESOURCE_HUB_INTENT_EVENT, type ResourceHubIntent,
} from '../../features/devices/navigation';
import type { ResourceCatalogSelection } from '../../features/devices/resource_catalog';
import { openResourceConnectModal } from './add-modal';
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
  openConnectModal(editing?: HubResourceItem): void;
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
      canManage: hub.can_manage || ports.store.client.createHubItem !== undefined,
      hasColabPort: typeof ports.openColab === 'function',
      hasRemoteAccessPort: typeof ports.openRemoteAccess === 'function',
      savingCharter: internal.savingCharter,
      resettingHealth: internal.resettingHealth,
    };
  };

  let handle: SurfaceHandle<ResourceHubViewState> | null = null;
  const repaint = () => {
    if (disposed || !handle) return;
    handle.update(buildModel());
  };

  const openConnectModal = (editing?: HubResourceItem) => {
    if (disposed) return;
    closeModal?.();
    const hub = projectHubFromDevicesSnapshot(internal.snapshot);
    closeModal = openResourceConnectModal({
      presets: hub.presets,
      editing,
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

  const actions: Parameters<typeof renderResourceHubView>[1] = {
    onBack: () => ports.backToChat(),
    onRefresh: () => { void ports.store.refresh(); },
    onOpenConnect: () => openConnectModal(),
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
        onProbe: item.managed ? () => void actions.onProbeItem(item) : undefined,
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

  window.addEventListener(RESOURCE_HUB_INTENT_EVENT, onIntent);
  window.addEventListener('tofu:language-change', onLangChange);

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
      handle?.dispose();
      handle = null;
    },
  };
}
