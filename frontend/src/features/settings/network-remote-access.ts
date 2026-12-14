/** Live Public Tunnel & Mobile QR summary card inside Settings → Network.
 *
 * Reuses the shared Devices/Resources live store so opening Settings → Network
 * surfaces the active public URL and one-click tunnel console with zero extra
 * boot requests.
 */
import { t } from '../../i18n';
import { toast } from '../../ui';
import { isValidHubSnapshot } from '../devices/hub-model';
import type { DevicesSnapshot } from '../devices/live';
import { getDevicesStore } from '../devices/shell';

let wired = false;

export function syncNetworkRemoteAccessCard(
  snapshot: DevicesSnapshot,
  doc: Document = document,
): void {
  const card = doc.getElementById('settingsNetworkRemoteAccessCard');
  if (!card) return;
  const rawHub = snapshot.sources?.hub?.state === 'ok' ? snapshot.sources.hub.value : null;
  const serverHub = isValidHubSnapshot(rawHub) ? rawHub : null;
  const active = Boolean(serverHub?.summary.highlights.remote_access_active);
  const url = serverHub?.summary.highlights.remote_access_url?.trim() || '';

  card.dataset.active = active ? 'true' : 'false';

  const statusEl = doc.getElementById('settingsNetworkRemoteStatus');
  if (statusEl) {
    statusEl.textContent = active
      ? t('devicesPage.remote.liveBannerTitle')
      : t('devicesPage.remote.introLead');
  }

  const urlRow = doc.getElementById('settingsNetworkRemoteUrlRow');
  const urlCode = doc.getElementById('settingsNetworkRemoteUrl');
  if (urlRow && urlCode) {
    if (active && url) {
      urlCode.textContent = url;
      urlRow.hidden = false;
    } else {
      urlCode.textContent = '';
      urlRow.hidden = true;
    }
  }

  const openBtn = doc.getElementById('settingsNetworkRemoteOpenBtn');
  if (openBtn) {
    openBtn.textContent = active
      ? t('devicesPage.hub.mobileConnectLive')
      : t('devicesPage.hub.mobileConnectBtn');
  }
}

export function mountNetworkRemoteAccessCard(doc: Document = document): void {
  if (wired) return;
  const card = doc.getElementById('settingsNetworkRemoteAccessCard');
  if (!card) return;
  wired = true;

  const copyBtn = doc.getElementById('settingsNetworkRemoteCopyBtn');
  copyBtn?.addEventListener('click', () => {
    const url = doc.getElementById('settingsNetworkRemoteUrl')?.textContent?.trim();
    if (!url) return;
    void navigator.clipboard.writeText(url).then(
      () => toast(t('devicesPage.wizard.copied'), { variant: 'success' }),
      () => toast(url, { variant: 'info' }),
    );
  });

  const store = getDevicesStore();
  store.subscribe((snapshot) => syncNetworkRemoteAccessCard(snapshot, doc));
  window.addEventListener('tofu:language-change', () => {
    syncNetworkRemoteAccessCard(store.snapshot(), doc);
  });
}

mountNetworkRemoteAccessCard();
