import '../styles/application/38-devices.css';
/** Lazy Devices workspace (`#/devices`): the fleet page, the device drawer (`#/devices/<key>`) and the
 * add-device wizard (`#/devices/add`). Only this adapter knows the application shell; the page reads the
 * shared live store. Entry point: _mountDevicesPage (the workspace loader in application.ts).
 * Dependencies: page-host mount lifetime, the devices feature modules.
 */
import { t } from '../i18n';
import { toast } from '../ui';
import { attachPendingComposerIntent } from '../conversation/application/turn-intent';
import { featureRegistry } from '../feature-registry';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import {
  goToWorkspace, hasMountedWorkspace, mountWorkspacePage, showWorkspace, workspacePath,
} from '../application-shell/page-host';
import { mountDevicesPage } from './devices/page';
import { completeColabPopup } from './devices/colab-oauth';
import { openColab } from './devices/colab';
import { openGdrive } from './devices/gdrive';
import { openRemoteAccess } from './devices/remote_access';
import { openResourceChange, prepareResourceChange } from './devices/resource_change';
import { openDeviceDrawer } from './devices/drawer';
import { openAddDeviceWizard } from './devices/wizard';
import { closeDevicesOverlay, openDevicesOverlay, openBrowserAccessSettings, jumpToSettingsTab } from './devices/navigation';
import { ensureRelay } from './devices/relay';
import { getDevicesStore } from './devices/shell';
import type { ResourceChange } from './devices/model';

function safeDecodeURIComponent(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function pageBase(): string {
  const origin = window.location.origin;
  if (!/^https?:\/\//.test(origin)) return '';
  return origin + window.location.pathname.replace(/\/(?:index\.html)?$/, '');
}

function openBrowserExtension(): () => void {
  return () => {
    const open = window.TofuModules?.resolveAction('openBrowserExtensionModal');
    if (typeof open === 'function') { void open(); return; }
    void openBrowserAccessSettings().catch((error: unknown) =>
      console.warn('[devices] browser setup is unavailable', error));
  };
}

function openSettingsTab(tab: string): void {
  void jumpToSettingsTab(tab).catch((error: unknown) =>
    console.warn('[devices] Settings navigation unavailable', error));
}

let activeGlobalRemoteClose: (() => void) | null = null;

/** Open the Public Tunnel & Mobile QR Connect console directly over any active
 * workspace (Chat, Paper, World, Settings) without navigating away. */
export function openGlobalRemoteAccess(): void {
  if (activeGlobalRemoteClose) {
    activeGlobalRemoteClose();
    activeGlobalRemoteClose = null;
  }
  const store = getDevicesStore();
  let closeHandle: (() => void) | null = null;
  closeHandle = openRemoteAccess(
    store.client,
    () => {
      if (activeGlobalRemoteClose === closeHandle) activeGlobalRemoteClose = null;
      void store.refresh();
    },
    () => { void store.refresh(); },
    {
      openNetworkSettings: () => {
        closeHandle?.();
        openSettingsTab('network');
      },
    },
  );
  activeGlobalRemoteClose = closeHandle;
}

export function _mountDevicesPage(): void {
  if (hasMountedWorkspace('devices')) { showWorkspace('devices'); return; }
  const legacy = featureRegistry as unknown as Record<string, any>;
  if (legacy.paperMode) legacy.exitPaperMode?.();
  if (legacy.imageGenMode) legacy.exitImageGenMode?.();
  showWorkspace('devices');
  const root = document.getElementById('devicesPageContainer');
  if (!root) throw new Error('Devices page container is missing');
  const store = getDevicesStore();
  interface Overlay {
    path: string;
    close: () => void;
    restoreFocus: boolean;
    resumeOnReturn?: () => void;
  }
  let current: Overlay | null = null;
  let opener: { path: string; focusKey: string; review?: ResourceChange; resumeAfterApply?: () => void } | undefined;
  let disposed = false;
  let routedPath = workspacePath();
  let routeRevision = 0;
  const openChild = (path: string, focusKey: string, review?: ResourceChange, resumeAfterApply?: () => void) => {
    opener = { path, focusKey, review, resumeAfterApply };
    if (workspacePath() === path) {
      route(path);
    } else {
      openDevicesOverlay(path);
    }
  };
  // Only owner dismissal returns the address to the list; route-driven teardown never writes history.
  const route = (path: string) => {
    if (routedPath !== path) {
      routedPath = path;
      routeRevision++;
    }
    if (current?.path === path) return;
    const pending = opener?.path === path ? opener : undefined;
    const initialReview = pending?.review;
    const resumeAfterApply = pending?.resumeAfterApply;
    if (opener) {
      delete opener.review;
      delete opener.resumeAfterApply;
    }
    const previous = current;
    current = null;
    previous?.close();
    const [, sub = '', ...rest] = path.split('/');
    if (!sub) {
      if (previous?.resumeOnReturn) previous.resumeOnReturn();
      else if (previous?.restoreFocus) page.focus(opener?.path === previous.path ? opener.focusKey : 'back');
      return;
    }
    const entry: Overlay = { path, close: () => {}, restoreFocus: true };
    const closed = () => { if (current === entry) closeDevicesOverlay(path, route); };
    current = entry;
    if (sub === 'add') {
      const confirm = rest.length ? safeDecodeURIComponent(rest.join('/')) : undefined;
      entry.close = openAddDeviceWizard(store, {
        pageBase, openBrowserExtension: openBrowserExtension(),
        openDesktopDownloads: () => {
          entry.restoreFocus = false;
          openSettingsTab('desktop-downloads');
        },
        openMobile: () => openDevicesOverlay('resources/remote'),
      }, confirm, closed);
    } else if (sub === 'colab' && rest.length === 2 && rest[0] === 'complete' && /^[a-f0-9]{64}$/.test(rest[1])) {
      entry.close = completeColabPopup(rest[1], closed);
    } else if (sub === 'colab' && (rest.length === 0 || (rest.length === 1 && rest[0] === 'authorization-failed'))) {
      entry.close = openColab(
        store.client,
        rest.length > 0,
        () => { void store.refresh(); closed(); },
        id => {
          window.history.replaceState(window.history.state, '', `#/devices/changes/${id}`);
          if (opener?.path === path) opener.path = `devices/changes/${id}`;
          route(`devices/changes/${id}`);
        },
        allocationId => {
          goToWorkspace('chat');
          attachPendingComposerIntent(
            {
              intent: 'devices.colab.use',
              ...(allocationId ? { params: { allocationId } } : {}),
              displayLabel: allocationId
                ? `Colab · ${allocationId}`
                : 'Google Colab',
            },
            { doc: document },
          );
        },
      );
    } else if (sub === 'gdrive' && (rest.length === 0 || (rest.length === 1 && rest[0] === 'authorization-failed'))) {
      entry.close = openGdrive(
        store.client,
        rest.length > 0,
        () => {
          void store.refresh();
          closed();
        },
        () => {
          goToWorkspace('chat');
          attachPendingComposerIntent(
            {
              intent: 'devices.gdrive.use',
              displayLabel: 'Google Drive',
            },
            { doc: document },
          );
        },
      );
    } else if (sub === 'remote' && rest.length === 0) {
      entry.close = openRemoteAccess(
        store.client,
        () => {
          void store.refresh();
          closed();
        },
        () => { void store.refresh(); },
        {
          openNetworkSettings: () => {
            entry.restoreFocus = false;
            closed();
            openSettingsTab('network');
          },
        },
      );
    } else if (sub === 'changes' && rest.length === 1 && /^rch-[a-f0-9]{32}$/.test(rest[0] ?? '')) {
      entry.close = openResourceChange(store, rest[0]!, applied => {
        if (current !== entry || workspacePath() !== path) return;
        if (applied) entry.resumeOnReturn = resumeAfterApply;
        closed();
      }, allocationId => {
        goToWorkspace('chat');
        attachPendingComposerIntent(
          {
            intent: 'devices.colab.use',
            ...(allocationId ? { params: { allocationId } } : {}),
            displayLabel: allocationId ? `Colab · ${allocationId}` : 'Google Colab',
          },
          { doc: document },
        );
      }, initialReview, resumeAfterApply ? { returnToPreflight: true } : undefined);
    } else {
      entry.close = openDeviceDrawer(store, safeDecodeURIComponent([sub, ...rest].join('/')),
        {
          ensureRelay: () => ensureRelay(),
          openBrowserAccess: () => {
            // Parent history traversal can arrive after Settings has already taken focus.
            entry.restoreFocus = false;
            return openBrowserAccessSettings();
          },
          openPairing: nodeId => {
            if (current !== entry || workspacePath() !== path) return;
            const pairingPath = nodeId ? `devices/add/${encodeURIComponent(nodeId)}` : 'devices/add';
            if (opener?.path === path) opener.path = pairingPath;
            window.history.replaceState(window.history.state, '', `#/${pairingPath}`);
            route(pairingPath);
          },
        }, closed);
    }
  };
  const page = mountDevicesPage(root, store, {
    backToChat: () => goToWorkspace('chat'),
    askResources: resource => {
      goToWorkspace('chat');
      const resId = resource?.id || resource?.address || '';
      const resName = resource?.name || resId || t('devicesPage.resources.inventory');
      const resourceKind = resource?.registration?.kind;
      attachPendingComposerIntent(
        {
          intent: 'devices.resource.use',
          params: {
            resourceId: resId,
            ...(resourceKind ? { resourceKind } : {}),
            name: resName,
            ...(resource?.customPrompt ? { instruction: resource.customPrompt } : {}),
          },
          displayLabel: `${t('devicesPage.resources.inventory')}: ${resName}`,
        },
        { doc: document },
      );
    },
    openColab: () => openChild('devices/colab', 'colab'),
    openGdrive: () => openChild('devices/gdrive', 'gdrive'),
    openRemoteAccess: () => openChild('devices/remote', 'remote'),
    openResourceChange: id => openChild(`devices/changes/${id}`, 'add'),
    prepareResourceReview: async (request, focusKey, resumeAfterApply) => {
      const path = workspacePath();
      const revision = routeRevision;
      const isCurrent = () => !disposed && !current && revision === routeRevision && workspacePath() === path;
      if (!isCurrent()) return;
      try {
        const review = await prepareResourceChange(store, request);
        if (isCurrent()) openChild(`devices/changes/${review.id}`, focusKey, review, resumeAfterApply);
      } catch (error) {
        if (isCurrent()) toast(error instanceof Error ? error.message : t('devicesPage.resources.unavailable'),
          { variant: 'error' });
      }
    },
    openDevice: key => openChild(`devices/${encodeURIComponent(key)}`, `open:${key}`),
    openWizard: (nodeId, focusKey) => openChild(nodeId ? `devices/add/${encodeURIComponent(nodeId)}` : 'devices/add', focusKey),
    openSettingsTab,
    ensureRelay: () => ensureRelay(),
  });
  mountWorkspacePage(() => {
    disposed = true;
    const previous = current;
    current = null;
    previous?.close();
    page.dispose();
  }, route);
  const path = workspacePath();
  if ((path.startsWith('devices/') && path !== 'devices/')
      || (path.startsWith('resources/') && path !== 'resources/')) {
    route(path);
  } else {
    page.focus('back');
  }
}
(featureRegistry as unknown as Record<string, unknown>)._mountDevicesPage = _mountDevicesPage;
export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  return invokeFeatureEntry('devices', name, args, stub);
}
