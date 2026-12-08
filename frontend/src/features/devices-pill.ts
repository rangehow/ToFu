/** Sidebar Resource Hub dock, Quick-Peek popover, and welcome browser-extension CTA.
 *
 * The anchor (`#sidebarDevicesPill`, index.html) links directly to `#/resources`, so it works before this
 * module loads; this idle-loaded module fills in the unified live telemetry (nodes, compute/Colab, network,
 * cloud drives & storage, subscriptions) from the shared DevicesStore and powers the floating Quick-Peek
 * popover above the sidebar footer without forcing a full-page switch.
 * Entry point: mountDevicesPill. Dependencies: devices store, hub-model, i18n.
 */
import { t } from '../i18n';
import { goToWorkspace } from '../application-shell/page-host';
import { isValidHubSnapshot, projectHubFromDevicesSnapshot, type HubCategory } from './devices/hub-model';
import type { DevicesSnapshot } from './devices/live';
import { summarizeFleet } from './devices/model';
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
    if (highlights.colab_connected) parts.push('Colab');
    if (highlights.cloud_drives > 0) {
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

const DOCK_PILLARS: ReadonlyArray<{ key: HubCategory; labelKey: 'devicesPage.hub.cat.nodes' | 'devicesPage.hub.cat.compute' | 'devicesPage.hub.cat.network' | 'devicesPage.hub.cat.storage' }> = [
  { key: 'nodes', labelKey: 'devicesPage.hub.cat.nodes' },
  { key: 'compute', labelKey: 'devicesPage.hub.cat.compute' },
  { key: 'network', labelKey: 'devicesPage.hub.cat.network' },
  { key: 'storage', labelKey: 'devicesPage.hub.cat.storage' },
];

const PEEK_ROWS: ReadonlyArray<{ key: HubCategory; labelKey: 'devicesPage.hub.cat.nodes' | 'devicesPage.hub.cat.compute' | 'devicesPage.hub.cat.network' | 'devicesPage.hub.cat.storage' | 'devicesPage.hub.cat.subscriptions' }> = [
  { key: 'nodes', labelKey: 'devicesPage.hub.cat.nodes' },
  { key: 'compute', labelKey: 'devicesPage.hub.cat.compute' },
  { key: 'network', labelKey: 'devicesPage.hub.cat.network' },
  { key: 'storage', labelKey: 'devicesPage.hub.cat.storage' },
  { key: 'subscriptions', labelKey: 'devicesPage.hub.cat.subscriptions' },
];

function collapseMobileSidebar(): void {
  const sidebar = document.getElementById('sidebar');
  const drawer = window.matchMedia('(max-width: 768px), (max-width: 1024px) and (pointer: coarse)').matches;
  if (!drawer || !sidebar || sidebar.classList.contains('collapsed')) return;
  const toggle = window.TofuModules?.resolveAction('toggleSidebar');
  if (typeof toggle === 'function') void toggle();
}

function navigateHub(category?: HubCategory, openAdd = false): void {
  goToWorkspace('resources');
  collapseMobileSidebar();
  window.setTimeout(() => {
    window.dispatchEvent(new CustomEvent('tofu:resource-hub-intent', {
      detail: { category: category ?? 'all', openAdd },
    }));
  }, 0);
}

let mounted = false;

export function mountDevicesPill(): void {
  const anchor = document.getElementById('sidebarDevicesPill');
  if (!anchor || mounted) return;
  mounted = true;

  const status = anchor.querySelector<HTMLElement>('[data-devices-pill-status]');
  const pillarsSlot = anchor.querySelector<HTMLElement>('[data-resource-dock-pillars]');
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

  const renderPillars = (snapshot: DevicesSnapshot) => {
    if (!pillarsSlot) return;
    if (snapshot.loading && !snapshot.fleet && snapshot.sources?.hub?.state !== 'ok') {
      pillarsSlot.replaceChildren();
      return;
    }
    const hub = projectHubFromDevicesSnapshot(snapshot);
    const nodes: HTMLElement[] = [];
    for (const pillar of DOCK_PILLARS) {
      const counts = hub.summary.by_category[pillar.key] ?? { total: 0, online: 0, attention: 0 };
      const cell = document.createElement('span');
      cell.className = 'resource-dock__pillar';
      const val = document.createElement('span');
      val.className = 'resource-dock__pillar-val' + (
        counts.attention > 0 ? ' resource-dock__pillar-val--warn'
          : counts.online > 0 ? ' resource-dock__pillar-val--ok' : ''
      );
      val.textContent = `${counts.online}/${counts.total}`;
      const lbl = document.createElement('span');
      lbl.className = 'resource-dock__pillar-lbl';
      lbl.textContent = t(pillar.labelKey);
      cell.append(val, lbl);
      nodes.push(cell);
    }
    pillarsSlot.replaceChildren(...nodes);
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
    refreshBtn.className = 'resource-dock__peek-action';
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
      const name = document.createElement('span');
      name.className = 'resource-dock__peek-row-name';
      name.textContent = t(rowSpec.labelKey);
      const meta = document.createElement('span');
      meta.className = 'resource-dock__peek-row-meta';
      const extras: string[] = [`${counts.online}/${counts.total}`];
      if (rowSpec.key === 'compute' && hub.summary.highlights.colab_connected) extras.push('Colab');
      if (rowSpec.key === 'storage' && hub.summary.highlights.cloud_drives > 0) {
        extras.push(t('devicesPage.dock.drivesShort', { count: String(hub.summary.highlights.cloud_drives) }));
      }
      if (counts.attention > 0) extras.push(`!${counts.attention}`);
      meta.textContent = extras.join(' · ');
      btn.append(name, meta);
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
    const addBtn = document.createElement('button');
    addBtn.type = 'button';
    addBtn.className = 'resource-dock__peek-action resource-dock__peek-action--primary';
    addBtn.textContent = `+ ${t('devicesPage.add')}`;
    addBtn.addEventListener('click', () => {
      setPeekOpen(false);
      navigateHub(undefined, true);
    });
    actions.append(openBtn, addBtn);
    peekHost.replaceChildren(header, list, actions);
  };

  const paint = (snapshot: DevicesSnapshot) => {
    latestSnapshot = snapshot;
    const { text, tone } = pillStatus(snapshot);
    anchor.dataset.tone = tone;
    if (status) status.textContent = text;
    anchor.setAttribute('aria-label', `${t('devicesPage.pill.label')} · ${text}`);
    renderPillars(snapshot);
    if (peekOpen) renderPeek(snapshot);
    ctaVisible = welcomeInstallVisible(snapshot);
    syncWelcomeInstall();
  };

  getDevicesStore().subscribe(paint);
  // newChat() rebuilds the welcome screen; the last known connection state still applies.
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
