/** Overlay history for the lazy Devices workspace. The shell still owns workspace dispatch. */
import { goToWorkspace, workspacePath } from '../../application-shell/page-host';
import type { HubCategory } from './hub-model';

export type ResourceHubIntentCategory = 'all' | HubCategory;

export interface ResourceHubIntent {
  category?: ResourceHubIntentCategory;
  openAdd?: boolean;
  openRemote?: boolean;
  openGdrive?: boolean;
}

export const RESOURCE_HUB_INTENT_EVENT = 'tofu:resource-hub-intent';

let pendingResourceHubIntent: ResourceHubIntent | null = null;

/** Publish a Resource Hub navigation intent.
 * Stores the intent for a lazily mounted surface to consume on mount AND
 * dispatches the live event so an already mounted surface reacts immediately. */
export function publishResourceHubIntent(detail: ResourceHubIntent): void {
  pendingResourceHubIntent = { ...detail };
  window.dispatchEvent(new CustomEvent<ResourceHubIntent>(RESOURCE_HUB_INTENT_EVENT, {
    detail: { ...detail },
  }));
}

/** Consume and clear any pending Resource Hub intent published before mount. */
export function consumePendingResourceHubIntent(): ResourceHubIntent | null {
  const intent = pendingResourceHubIntent;
  pendingResourceHubIntent = null;
  return intent;
}

const LIST = 'devices';
const isListPath = (value: string): boolean => value === 'devices' || value === 'resources';

export function openDevicesOverlay(path: string): void {
  const fromList = isListPath(workspacePath());
  goToWorkspace(path);
  if (fromList) {
    // The hash assignment makes the child current synchronously. Its native hashchange mounts the overlay.
    window.history.replaceState({ tofuDevicesListParent: true }, '');
  }
}

export function closeDevicesOverlay(path: string, showList: (path: string) => void): void {
  if (workspacePath() !== path) return;
  if (window.history.state?.tofuDevicesListParent === true) {
    window.history.back();
  } else {
    // A direct link has no known parent entry behind it. Stay in the same workspace and update its route.
    const fallback = path.startsWith('resources/') ? 'resources' : LIST;
    window.history.replaceState(null, '', `#/${fallback}`);
    showList(fallback);
  }
}

export async function jumpToSettingsTab(tab: string): Promise<void> {
  const modules = window.TofuModules;
  if (!modules?.invokeFeature) throw new Error('Settings navigation unavailable');
  // invokeFeature excludes the routing stub. resolveAction can already be the real owner.
  await modules.invokeFeature('jumpToSetting', [tab], () => undefined);
}

/** The existing Search tab owns all grants; the section has no client/profile focus contract. */
export async function openBrowserAccessSettings(): Promise<void> {
  await jumpToSettingsTab('search');
  const access = document.getElementById('browserAccessList');
  if (!access) throw new Error('Browser access view unavailable');
  let disclosure = access.closest('details');
  while (disclosure) {
    disclosure.open = true;
    disclosure = disclosure.parentElement?.closest('details') ?? null;
  }
  access.tabIndex = -1;
  access.focus({ preventScroll: true });
  access.scrollIntoView({ block: 'center', behavior: 'auto' });
}
