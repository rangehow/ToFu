/** Sleek Sidebar Resource Hub dock, floating Quick-Peek popover, and welcome browser CTA.
 *
 * Keeps the sidebar footer whisper-quiet and single-tier (icon + title + live summary + dot)
 * while offering an instant floating Quick-Peek overview with 1-click category jump & resource add.
 */
import { t } from '../i18n';
import { goToWorkspace } from '../application-shell/page-host';
import { isValidHubSnapshot, projectHubFromDevicesSnapshot, type HubCategory } from './devices/hub-model';
import type { DevicesSnapshot } from './devices/live';
import { summarizeFleet } from './devices/model';
import { publishResourceHubIntent } from './devices/navigation';
import { getDevicesStore } from './devices/shell';

export function pillStatus(snapshot: DevicesSnapshot): { text: string; tone: 'ok' | 'warn' | 'off' | 'idle' } {
  if (snapshot.disconnected) return { text: t('devicesPage.pill.unreachable'), tone: 'off' };
  const rawHub = snapshot.sources?.hub?.state === 'ok' ? snapshot.sources.hub.value : null;
  const serverHub = isValidHubSnapshot(rawHub) ? rawHub : null;
  if (!snapshot.fleet && !serverHub) {
    return { text: t('devicesPage.pill.loading'), tone: 'idle' };
  }
  if (serverHub) {
    const hub = projectHubFromDevicesSnapshot(snapshot);
    const { online, total, attention, highlights } = hub.summary;
    const parts = [t('devicesPage.dock.readySummary', { online: String(online), total: String(total) })];
    if (highlights.remote_access_active) parts.push(t('devicesPage.remote.pillShort'));
    if (highlights.gdrive_connected) parts.push('Drive');
    if (highlights.colab_connected) parts.push('Colab');
    if ((highlights.domestic_drives ?? 0) > 0) {
      parts.push(t('devicesPage.hub.domesticDrivesShort', { count: String(highlights.domestic_drives) }));
    } else if (highlights.cloud_drives > 0) {
      parts.push(t('devicesPage.dock.drivesShort', { count: String(highlights.cloud_drives) }));
    }
    if (attention > 0) parts.push(t('devicesPage.pill.attention', { count: String(attention) }));
    return {
      text: parts.join(' · '),
      tone: attention > 0 ? 'warn' : online > 0 ? 'ok' : 'idle',
    };
  }
  const summary = snapshot.fleet ? summarizeFleet(snapshot.fleet) : { online: 0, total: 0, attention: 0 };
  const parts = [t('devicesPage.pill.online', { online: String(summary.online), total: String(summary.total) })];
  if (summary.attention) parts.push(t('devicesPage.pill.attention', { count: String(summary.attention) }));
  return { text: parts.join(' · '), tone: summary.attention ? 'warn' : summary.online ? 'ok' : 'idle' };
}

/** Only a confirmed, connected browser client retires the install recommendation. */
export function welcomeInstallVisible(snapshot: DevicesSnapshot): boolean {
  const browsers = snapshot.sources?.browsers;
  if (!browsers || browsers.state !== 'ok') return true;
  return browsers.value.length === 0;
}

const PEEK_ROWS: ReadonlyArray<{
  key: HubCategory;
  labelKey:
    | 'devicesPage.hub.cat.nodes'
    | 'devicesPage.hub.cat.compute'
    | 'devicesPage.hub.cat.storage'
    | 'devicesPage.hub.cat.knowledge'
    | 'devicesPage.hub.cat.network'
    | 'devicesPage.hub.cat.subscriptions';
}> = [
  { key: 'nodes', labelKey: 'devicesPage.hub.cat.nodes' },
  { key: 'compute', labelKey: 'devicesPage.hub.cat.compute' },
  { key: 'storage', labelKey: 'devicesPage.hub.cat.storage' },
  { key: 'knowledge', labelKey: 'devicesPage.hub.cat.knowledge' },
  { key: 'network', labelKey: 'devicesPage.hub.cat.network' },
  { key: 'subscriptions', labelKey: 'devicesPage.hub.cat.subscriptions' },
];

function collapseMobileSidebar(): void {
  const sidebar = document.getElementById('sidebar');
  const drawer = window.matchMedia('(max-width: 768px), (max-width: 1024px) and (pointer: coarse)').matches;
  if (!drawer || !sidebar || sidebar.classList.contains('collapsed')) return;
  const toggle = window.TofuModules?.resolveAction('toggleSidebar');
  if (typeof toggle === 'function') void toggle();
}

function navigateHub(category?: HubCategory, opts?: { openAdd?: boolean; openRemote?: boolean }): void {
  publishResourceHubIntent({
    category: category ?? 'all',
    openAdd: opts?.openAdd ?? false,
    ...(opts?.openRemote ? { openRemote: true } : {}),
  });
  goToWorkspace('resources');
  collapseMobileSidebar();
}

export function syncRemoteAccessTopbar(snapshot: DevicesSnapshot, doc: Document = document): void {
  const btn = doc.getElementById('remoteAccessTopbarBtn');
  if (!btn) return;
  const rawHub = snapshot.sources?.hub?.state === 'ok' ? snapshot.sources.hub.value : null;
  const serverHub = isValidHubSnapshot(rawHub) ? rawHub : null;
  const active = Boolean(serverHub?.summary.highlights.remote_access_active);
  const url = serverHub?.summary.highlights.remote_access_url?.trim() || '';
  btn.dataset.active = active ? 'true' : 'false';
  const label = btn.querySelector<HTMLElement>('[data-remote-topbar-label]');
  if (label) {
    label.textContent = active ? t('devicesPage.hub.mobileConnectLive') : t('devicesPage.hub.mobileConnectBtn');
  }
  const title = active && url
    ? `${t('devicesPage.remote.title')} · ${url}`
    : t('devicesPage.remote.title');
  btn.title = title;
  btn.setAttribute('aria-label', title);
}

/** Keep the topbar Authenticated Browser indicator synced with live DevicesStore state. */
export function syncBrowserTopbar(snapshot: DevicesSnapshot, doc: Document = document): void {
  const btn = doc.getElementById('browserStatusTopbarBtn');
  if (!btn) return;
  const browsers = snapshot.sources?.browsers?.state === 'ok' ? snapshot.sources.browsers.value : [];
  const connected = browsers.length > 0;
  btn.dataset.connected = connected ? 'true' : 'false';
  const label = btn.querySelector<HTMLElement>('[data-browser-topbar-label]');
  if (label) {
    label.textContent = connected
      ? t('browserHub.topbarConnected')
      : t('browserHub.topbarDisconnected');
  }
  const title = connected
    ? `${t('browserHub.topbarTitle')} · ${t('browserHub.topbarConnected')}`
    : t('browserHub.topbarTitle');
  btn.title = title;
  btn.setAttribute('aria-label', title);
}

let mounted = false;

export function mountDevicesPill(): void {
  const anchor = document.getElementById('sidebarDevicesPill');
  if (!anchor || mounted) return;
  mounted = true;

  const status = anchor.querySelector<HTMLElement>('[data-devices-pill-status]');
  const peekBtn = document.getElementById('resourceDockPeekBtn') as HTMLButtonElement | null;
  const peekHost = document.getElementById('resourceDockPeek');
  const dockRoot = document.getElementById('sidebarResourceDock');

  let ctaVisible = true;
  let peekOpen = false;
  let latestSnapshot: DevicesSnapshot = getDevicesStore().snapshot();

  const syncWelcomeInstall = () => {
    if (!document.getElementById('welcome')) return;
    document.querySelectorAll<HTMLElement>('#welcomeBrowserInstall')
      .forEach(element => { element.hidden = !ctaVisible; });
  };

  const setPeekOpen = (open: boolean) => {
    peekOpen = open;
    if (peekHost) peekHost.hidden = !open;
    if (peekBtn) peekBtn.setAttribute('aria-expanded', open ? 'true' : 'false');
    if (open) renderPeek(latestSnapshot);
  };

  const renderPeek = (snapshot: DevicesSnapshot) => {
    if (!peekHost || !peekOpen) return;
    const hub = projectHubFromDevicesSnapshot(snapshot);
    const header = document.createElement('div');
    header.className = 'resource-dock__peek-header';
    const title = document.createElement('h4');
    title.className = 'resource-dock__peek-title';
    title.textContent = t('devicesPage.dock.peekTitle');
    const refreshBtn = document.createElement('button');
    refreshBtn.type = 'button';
    refreshBtn.className = 'resource-dock__peek-refresh';
    refreshBtn.textContent = t('devicesPage.colab.refresh');
    refreshBtn.addEventListener('click', () => { void getDevicesStore().refresh(); });
    header.append(title, refreshBtn);

    const list = document.createElement('div');
    list.className = 'resource-dock__peek-list';
    for (const rowSpec of PEEK_ROWS) {
      const counts = hub.summary.by_category[rowSpec.key] ?? { total: 0, online: 0, attention: 0 };
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'resource-dock__peek-row';

      const left = document.createElement('span');
      left.className = 'resource-dock__peek-row-left';
      const dot = document.createElement('span');
      dot.className = 'resource-dock__peek-dot' + (
        counts.attention > 0 ? ' resource-dock__peek-dot--warn'
          : counts.online > 0 ? ' resource-dock__peek-dot--ok' : ''
      );
      const name = document.createElement('span');
      name.className = 'resource-dock__peek-row-name';
      name.textContent = t(rowSpec.labelKey);
      left.append(dot, name);

      const meta = document.createElement('span');
      meta.className = 'resource-dock__peek-row-meta';
      const extras: string[] = [`${counts.online}/${counts.total}`];
      if (rowSpec.key === 'compute' && hub.summary.highlights.colab_connected) extras.push('Colab');
      if (rowSpec.key === 'storage' && hub.summary.highlights.gdrive_connected) extras.push('Drive');
      if (rowSpec.key === 'network' && hub.summary.highlights.remote_access_active) extras.push(t('devicesPage.remote.pillShort'));
      if (rowSpec.key === 'storage' && hub.summary.highlights.cloud_drives > 0) {
        extras.push(t('devicesPage.dock.drivesShort', { count: String(hub.summary.highlights.cloud_drives) }));
      }
      meta.textContent = extras.join(' · ');

      btn.append(left, meta);
      btn.addEventListener('click', () => {
        setPeekOpen(false);
        navigateHub(rowSpec.key);
      });
      list.append(btn);
    }

    const actions = document.createElement('div');
    actions.className = 'resource-dock__peek-actions';
    const openBtn = document.createElement('button');
    openBtn.type = 'button';
    openBtn.className = 'resource-dock__peek-action';
    openBtn.textContent = t('devicesPage.dock.openHub');
    openBtn.addEventListener('click', () => {
      setPeekOpen(false);
      navigateHub();
    });
    const mobileLive = Boolean(hub.summary.highlights.remote_access_active);
    const mobileBtn = document.createElement('button');
    mobileBtn.type = 'button';
    mobileBtn.className = mobileLive
      ? 'resource-dock__peek-action resource-dock__peek-action--full resource-dock__peek-action--live'
      : 'resource-dock__peek-action resource-dock__peek-action--full';
    mobileBtn.textContent = mobileLive
      ? t('devicesPage.hub.mobileConnectLive')
      : t('devicesPage.hub.mobileConnectBtn');
    mobileBtn.addEventListener('click', () => {
      setPeekOpen(false);
      collapseMobileSidebar();
      const openDirect = window.TofuModules?.resolveAction('openRemoteAccess');
      if (typeof openDirect === 'function') {
        void openDirect();
      } else {
        navigateHub(undefined, { openRemote: true });
      }
    });
    const addBtn = document.createElement('button');
    addBtn.type = 'button';
    addBtn.className = 'resource-dock__peek-action resource-dock__peek-action--primary';
    addBtn.textContent = `+ ${t('devicesPage.add')}`;
    addBtn.addEventListener('click', () => {
      setPeekOpen(false);
      navigateHub(undefined, { openAdd: true });
    });
    actions.append(openBtn, addBtn, mobileBtn);
    peekHost.replaceChildren(header, list, actions);
  };

  const paint = (snapshot: DevicesSnapshot) => {
    latestSnapshot = snapshot;
    const { text, tone } = pillStatus(snapshot);
    anchor.dataset.tone = tone;
    if (status) status.textContent = text;
    anchor.setAttribute('aria-label', `${t('devicesPage.pill.label')} · ${text}`);
    syncRemoteAccessTopbar(snapshot);
    syncBrowserTopbar(snapshot);
    if (peekOpen) renderPeek(snapshot);
    ctaVisible = welcomeInstallVisible(snapshot);
    syncWelcomeInstall();
  };

  getDevicesStore().subscribe(paint);
  const chatInner = document.getElementById('chatInner');
  if (chatInner) new MutationObserver(syncWelcomeInstall).observe(chatInner, { childList: true });

  anchor.addEventListener('click', () => {
    setPeekOpen(false);
    collapseMobileSidebar();
  });

  if (peekBtn && peekHost) {
    peekBtn.addEventListener('click', event => {
      event.stopPropagation();
      setPeekOpen(!peekOpen);
    });
    document.addEventListener('click', event => {
      if (!peekOpen) return;
      if (dockRoot && event.target instanceof Node && dockRoot.contains(event.target)) return;
      setPeekOpen(false);
    });
    document.addEventListener('keydown', event => {
      if (peekOpen && event.key === 'Escape') {
        setPeekOpen(false);
        peekBtn.focus();
      }
    });
  }

  window.addEventListener('tofu:language-change', () => paint(getDevicesStore().snapshot()));
}
