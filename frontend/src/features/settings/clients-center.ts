/**
 * Multi-Client Center (`#settingsTab_clients`),
 * lazily loaded under Settings → Connections (`connections: ['clients', 'network', 'devices']`).
 *
 * Unifies all client platforms in one cockpit reusing existing authorities:
 *  - Desktop App (Windows / macOS / Linux): live nodes count, verified installers + GitHub Releases fallback,
 *    one-line install commands (`install.sh` / `install.ps1`), 1-click Pair (`tofu://pair`).
 *  - Mobile & Web / PWA (Android / iOS / Browser): Remote Access status, LAN/Public Web QR + localhost hint,
 *    destination toggle (`/` vs `#/resources`), 1-click Passwordless Magic Login Link & QR, PWA install prompt,
 *    iOS Safari / Android Chrome guide, Android APK / iOS download rows.
 *  - Browser Extension (Chrome / Edge): live connected extensions count, version, Protocol v2 / DevTools Bridge,
 *    1-click Install/Upgrade, quick jump to Capability & Authorization → Browser Boundaries.
 *  - Headless Node CLI, IDE/MCP & TypeScript SDK: `tofu node --join`, Developer Integrations jump, `@rangehow/tofu-sdk`.
 */
import { errorMessage } from '../../api/errors';
import { resolvePath } from '../../api/transport';
import { copyTextToClipboard } from '../../core/clipboard';
import { featureRegistry } from '../../feature-registry';
import { t } from '../../i18n';
import { createButton, createDisclosureSummary, toast } from '../../ui';
import { availableWebInstall, webInstallChanges } from '../../web-install';
import { clientLink } from '../devices/client-links';
import { el } from '../devices/dom';
import type { DevicesSnapshot, DevicesStore } from '../devices/live';
import { openDevicesOverlay } from '../devices/navigation';
import type { MobileLinkResult, RemoteAccessStatus } from '../devices/remote_access';
import { getDevicesStore } from '../devices/shell';
import {
  buildClientAccessUrl,
  downloadClientShortcut,
  webBase,
  type ClientAccessDestination,
} from './client-access';
import {
  DESKTOP_INSTALL_CMD_UNIX,
  DESKTOP_INSTALL_CMD_WIN,
  distributionStatusLabel,
  stgDownloadLinks,
  stgResolveArch,
  type ClientHealth,
  type DesktopStatus,
} from './client-downloads';

interface BrowserStatusPayload {
  connected?: boolean;
  clients?: Array<{
    client_id?: string;
    name?: string;
    profile?: string;
    ext_version?: string;
    protocol_version?: number;
    capabilities?: string[];
  }>;
  servedExtVersion?: string;
  clientProtocolVersion?: number;
  capabilities?: string[];
}

interface ClientsRuntime {
  Api?: {
    desktop?: { status(arch?: string, options?: { signal?: AbortSignal; os?: string }): Promise<DesktopStatus | null> };
    health?: { info(options?: { signal?: AbortSignal }): Promise<ClientHealth | null> };
    browser?: { status(): Promise<BrowserStatusPayload | null> };
  };
  closeSettings?: () => void;
  switchSettingsTab?: (tabId: string) => void;
  openBrowserExtensionModal?: (options?: { browserUpgrade?: boolean }) => void;
}

interface ClientsCenterState {
  devices: DevicesSnapshot | null;
  arch: string;
  desktopStatus: DesktopStatus | null;
  desktopLoaded: boolean;
  health: ClientHealth | null;
  remoteStatus: RemoteAccessStatus | null;
  remoteLoaded: boolean;
  browserStatus: BrowserStatusPayload | null;
  destination: ClientAccessDestination;
  mintingMagic: boolean;
  magicResult: MobileLinkResult | null;
}

const HEADLESS_NODE_CMD = 'tofu node --join <PAIR_CODE>';
const SDK_SNIPPET = `npm i @rangehow/tofu-sdk\n\nimport { createTofuClient } from '@rangehow/tofu-sdk';\nconst tofu = createTofuClient({ baseUrl: '<YOUR_TOFU_URL>', token: '<YOUR_TOFU_PAT>' });`;

let state: ClientsCenterState = initialState();
let generation = 0;
let activeDoc: Document = document;
let abortController: AbortController | null = null;
let unsubscribeStore: (() => void) | null = null;
let languageListener: (() => void) | null = null;
let webInstallListener: (() => void) | null = null;

function initialState(): ClientsCenterState {
  return {
    devices: null,
    arch: '',
    desktopStatus: null,
    desktopLoaded: false,
    health: null,
    remoteStatus: null,
    remoteLoaded: false,
    browserStatus: null,
    destination: 'chat',
    mintingMagic: false,
    magicResult: null,
  };
}

function runtime(): ClientsRuntime {
  return featureRegistry as unknown as ClientsRuntime;
}

async function copyCommand(text: string): Promise<void> {
  if (await copyTextToClipboard(text)) {
    toast(t('devicesPage.wizard.copied'), { variant: 'success' });
  } else {
    toast(t('convLifecycle.copyFailed'), { variant: 'warning' });
  }
}

function formatExpiry(epoch: number | undefined): string {
  if (!epoch || !Number.isFinite(epoch)) return '—';
  const ms = epoch > 1e12 ? epoch : epoch * 1000;
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return String(epoch);
  }
}

function openOverlay(path: string): void {
  runtime().closeSettings?.();
  openDevicesOverlay(path);
}

function resolveActiveWebAccess(status: RemoteAccessStatus | null): {
  mode: 'public' | 'lan' | 'local-only';
  url: URL | null;
  qr: string | null;
  isLan: boolean;
} {
  const local = webBase(new URL(resolvePath('/'), location.origin).href);
  const publicLink = status?.runtime?.state === 'running' ? status.connect : null;
  const link = local && local.href === webBase(status?.lan?.url)?.href
    ? status?.lan
    : webBase(publicLink?.url)
      ? publicLink
      : status?.lan;
  const base = webBase(link?.url);
  const url = local ?? base ?? null;
  if (!url) {
    return { mode: 'local-only', url: null, qr: null, isLan: false };
  }
  const same = url.href === base?.href;
  const qr = same && link?.web_qr?.startsWith('data:image/png;base64,') ? link.web_qr : null;
  const isPublic = Boolean(publicLink && link === publicLink);
  return {
    mode: isPublic ? 'public' : 'lan',
    url,
    qr,
    isLan: link === status?.lan,
  };
}

async function handleMintMagicLink(store: DevicesStore, targetUrl: string | undefined): Promise<void> {
  if (!store.client.mintMobileLink || state.mintingMagic) return;
  const currentGen = generation;
  state.mintingMagic = true;
  render(activeDoc);
  try {
    const res = await store.client.mintMobileLink({
      label: 'Multi-Client Center',
      ttl_days: 30,
      ...(targetUrl ? { url: targetUrl } : {}),
    });
    if (currentGen !== generation) return;
    state.magicResult = res;
    if (res?.login_url) {
      await copyCommand(res.login_url);
    }
  } catch (err) {
    if (currentGen === generation) {
      toast(t('devicesPage.error.save', { message: errorMessage(err) }), { variant: 'error' });
    }
  } finally {
    if (currentGen === generation) {
      state.mintingMagic = false;
      render(activeDoc);
    }
  }
}

function renderHero(store: DevicesStore): HTMLElement {
  const hero = el('section', 'cc-hero');
  const copy = el('div', 'cc-hero__copy');
  copy.append(
    el('h3', 'cc-hero__title', t('settings.clients.title')),
    el('p', 'cc-hero__desc', t('settings.clients.subtitle')),
  );
  const actions = el('div', 'cc-hero__actions');
  if (state.health?.version) {
    actions.append(el('span', 'cc-badge', `v${state.health.version}`));
  }
  actions.append(createButton({
    label: t('settings.clientRefresh'),
    variant: 'secondary',
    size: 'sm',
    onClick: () => {
      void store.refresh();
      void refreshClientsData(store);
    },
  }));
  hero.append(copy, actions);
  return hero;
}

function renderDesktopCard(): HTMLElement {
  const card = el('section', 'cc-card');
  card.id = 'clientsDesktopCard';

  const nodes = (state.devices?.fleet?.rows ?? []).filter(
    (row) => row.kind === 'computer' || row.kind === 'server',
  );
  const online = nodes.filter((row) => row.state === 'online').length;

  const head = el('div', 'cc-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'cc-card__title', t('settings.clients.desktopTitle')),
    el('p', 'cc-card__desc', t('settings.clients.desktopDesc')),
  );
  const meta = el('div', 'cc-card__meta');
  meta.append(el(
    'span',
    `cc-badge ${online > 0 ? 'cc-badge--ok' : ''}`,
    t('settings.clients.desktopNodesCount', { online: String(online), total: String(nodes.length) }),
  ));
  const distStatus = state.desktopStatus?.distribution_status;
  const distText = distributionStatusLabel(distStatus);
  if (distText) {
    meta.append(el(
      'span',
      `cc-badge ${distStatus === 'ready' ? 'cc-badge--ok' : 'cc-badge--warn'}`,
      distText,
    ));
  }
  head.append(titleWrap, meta);
  card.append(head);

  // Verified local installer downloads + GitHub Releases fallback
  const dlHost = el('div', 'stg-mobile-card');
  dlHost.id = 'clientsDesktopDownloads';
  if (!state.desktopLoaded) {
    dlHost.textContent = t('settings.loading');
  } else {
    dlHost.innerHTML = stgDownloadLinks(state.desktopStatus, state.arch);
  }
  card.append(dlHost);

  // One-line CLI install commands (Unix & Windows)
  const cliGrid = el('div', 'cc-grid-two');
  for (const [labelKey, cmd] of [
    ['settings.clients.cliUnixLabel', DESKTOP_INSTALL_CMD_UNIX],
    ['settings.clients.cliWinLabel', DESKTOP_INSTALL_CMD_WIN],
  ] as const) {
    const sub = el('div', 'cc-subcard');
    sub.append(el('span', 'ac-section-label', t(labelKey)));
    const bar = el('div', 'cc-code-bar');
    const code = el('code', '', cmd);
    code.dir = 'ltr';
    bar.append(
      code,
      createButton({
        label: t('settings.clients.copyCmd'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => void copyCommand(cmd),
      }),
    );
    sub.append(bar);
    cliGrid.append(sub);
  }
  card.append(cliGrid);

  const actions = el('div', 'cc-actions-row');
  const pairBtn = createButton({
    label: t('settings.clients.desktopPairBtn'),
    variant: 'primary',
    size: 'sm',
    onClick: () => openOverlay('resources/add'),
  });
  pairBtn.id = 'clientsDesktopPairBtn';
  actions.append(pairBtn);
  card.append(actions);
  return card;
}

function renderMobilePwaCard(store: DevicesStore): HTMLElement {
  const card = el('section', 'cc-card');
  card.id = 'clientsMobileCard';

  const access = resolveActiveWebAccess(state.remoteStatus);
  const head = el('div', 'cc-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'cc-card__title', t('settings.clients.mobileTitle')),
    el('p', 'cc-card__desc', t('settings.clients.mobileDesc')),
  );
  const meta = el('div', 'cc-card__meta');
  const modeTone = access.mode === 'public' ? 'cc-badge--ok' : access.mode === 'lan' ? 'cc-badge--accent' : 'cc-badge--warn';
  const modeLabel = access.mode === 'public'
    ? t('settings.clients.remoteLive')
    : access.mode === 'lan'
      ? t('settings.clients.remoteLanOnly')
      : t('settings.clients.remoteLocalOnly');
  meta.append(el('span', `cc-badge ${modeTone}`, modeLabel));
  head.append(titleWrap, meta);
  card.append(head);

  if (access.url) {
    const qrPanel = el('div', 'cc-qr-panel');
    if (access.qr) {
      const frame = el('div', 'cc-qr-frame');
      const img = el('img');
      img.src = access.qr;
      img.alt = t('settings.clientScan');
      frame.append(img);
      qrPanel.append(frame);
    }
    const body = el('div', 'cc-qr-body');
    if (access.qr) {
      body.append(el('strong', '', t(access.isLan ? 'settings.clientScanLan' : 'settings.clientScan')));
    }

    // Destination toggle: Chat (/) vs Resource Center (#/resources)
    const destBar = el('div', 'stg-client-dest-bar');
    destBar.setAttribute('role', 'group');
    destBar.setAttribute('aria-label', t('settings.clientDestLabel'));
    destBar.append(el('span', 'stg-client-dest-label', t('settings.clientDestLabel')));
    for (const [id, labelKey] of [
      ['chat', 'settings.clientDestChat'],
      ['resources', 'settings.clientDestResources'],
    ] as const) {
      const active = state.destination === id;
      const btn = el('button', `stg-client-dest-btn${active ? ' is-active' : ''}`, t(labelKey));
      btn.type = 'button';
      btn.dataset.clientsDest = id;
      btn.setAttribute('aria-pressed', active ? 'true' : 'false');
      btn.addEventListener('click', () => {
        if (state.destination === id) return;
        state.destination = id;
        render(activeDoc);
      });
      destBar.append(btn);
    }
    body.append(destBar);

    const destUrl = buildClientAccessUrl(access.url, state.destination);
    const urlBar = el('div', 'cc-code-bar');
    const urlCode = el('code', '', destUrl);
    urlCode.id = 'clientsMobileUrlCode';
    urlCode.dir = 'ltr';
    urlBar.append(
      urlCode,
      createButton({
        label: t('devicesPage.wizard.copy'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => void copyCommand(destUrl),
      }),
    );
    body.append(urlBar);

    const shortcutRow = el('div', 'cc-actions-row');
    const osOrder = /Macintosh/.test(navigator.userAgent) ? ['macOS', 'Windows'] as const : ['Windows', 'macOS'] as const;
    for (const os of osOrder) {
      shortcutRow.append(createButton({
        label: t('settings.clientShortcut', { os }),
        variant: 'ghost',
        size: 'sm',
        onClick: () => downloadClientShortcut(destUrl, os, state.destination),
      }));
    }
    body.append(shortcutRow);
    qrPanel.append(body);
    card.append(qrPanel);
  } else if (state.remoteLoaded) {
    const empty = el('div', 'stg-client-local-empty');
    empty.dataset.clientsLocalOnly = 'true';
    empty.append(
      el('span', '', t('settings.clientLocalOnlyHint')),
      createButton({
        label: t('settings.clientOpenRemoteQr'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => openOverlay('resources/remote'),
      }),
    );
    card.append(empty);
  }

  // Primary mobile actions: Magic Link/QR, Remote Access, PWA Install
  const actions = el('div', 'cc-actions-row');
  const magicBtn = createButton({
    label: state.mintingMagic ? t('settings.clients.mintMagicBusy') : t('settings.clients.mintMagicBtn'),
    variant: 'primary',
    size: 'sm',
    disabled: state.mintingMagic || !store.client.mintMobileLink,
    onClick: () => void handleMintMagicLink(store, access.url?.href),
  });
  magicBtn.id = 'clientsMintMagicBtn';
  actions.append(
    magicBtn,
    createButton({
      label: t('settings.mobileConnect'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => openOverlay('resources/remote'),
    }),
  );
  const pwaPrompt = availableWebInstall();
  if (pwaPrompt) {
    const pwaBtn = createButton({
      label: t('settings.clientInstall'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => {
        void pwaPrompt().catch(() => {
          toast(t('settings.mobileClientDesc'), { variant: 'info' });
        });
      },
    });
    pwaBtn.id = 'clientsWebInstallBtn';
    actions.append(pwaBtn);
  }
  card.append(actions);

  // Minted passwordless magic link & QR banner
  if (state.magicResult?.login_url) {
    const magic = state.magicResult;
    const banner = el('div', 'cc-magic-banner');
    banner.id = 'clientsMagicResultBanner';
    if (magic.login_qr?.startsWith('data:image/png;base64,')) {
      const qrFrame = el('div', 'cc-qr-frame');
      const img = el('img');
      img.src = magic.login_qr;
      img.alt = t('settings.clients.magicQrAlt');
      qrFrame.append(img);
      banner.append(qrFrame);
    }
    const copy = el('div', 'cc-qr-body');
    const urlCode = el('code', '', magic.login_url);
    urlCode.dir = 'ltr';
    const bar = el('div', 'cc-code-bar');
    bar.append(
      urlCode,
      createButton({
        label: t('devicesPage.wizard.copy'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => void copyCommand(magic.login_url),
      }),
      createButton({
        label: t('settings.integrations.dismiss'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          state.magicResult = null;
          render(activeDoc);
        },
      }),
    );
    copy.append(
      bar,
      el('span', 'ac-card__desc', t('settings.clients.magicExpires', { time: formatExpiry(magic.expires_at) })),
    );
    banner.append(copy);
    card.append(banner);
  }

  // Android APK / iOS download cards (or clear sideload/PWA status)
  const pkgGrid = el('div', 'cc-grid-two');
  const androidUrl = clientLink(state.health?.mobile_client_url);
  const iosUrl = clientLink(state.health?.ios_client_url);

  const androidSub = el('div', 'cc-subcard');
  const androidHead = el('div', 'ac-card__meta');
  androidHead.append(el('h5', 'cc-subcard__title', 'Android'));
  if (androidUrl && state.health?.mobile_client_version) {
    androidHead.append(el('span', 'cc-badge', `v${state.health.mobile_client_version}`));
  }
  androidSub.append(androidHead);
  if (androidUrl) {
    const link = el('a', 'stg-mobile-row', `${t('settings.mobileClientTitle')} · ${t('settings.mobileDownload')} ↓`);
    link.href = androidUrl;
    link.target = '_blank';
    link.rel = 'noopener noreferrer';
    androidSub.append(link);
  } else {
    androidSub.append(el('p', 'ac-card__desc', t('settings.clients.androidPwaStatus')));
  }

  const iosSub = el('div', 'cc-subcard');
  iosSub.append(el('h5', 'cc-subcard__title', 'iOS'));
  if (iosUrl) {
    const link = el('a', 'stg-mobile-row', `${t('settings.mobileClientTitle')} · ${t('settings.mobileDownload')} ↓`);
    link.href = iosUrl;
    link.target = '_blank';
    link.rel = 'noopener noreferrer';
    iosSub.append(link);
  } else {
    iosSub.append(el('p', 'ac-card__desc', t('settings.clients.iosPwaStatus')));
  }
  pkgGrid.append(androidSub, iosSub);
  card.append(pkgGrid);

  // iOS Safari / Android Chrome Add-to-Home-Screen guide
  const guide = document.createElement('details');
  guide.className = 'cc-pwa-guide';
  const summary = createDisclosureSummary(activeDoc, t('settings.clients.pwaGuideSummary'));
  const list = document.createElement('ul');
  list.append(
    el('li', '', t('settings.clients.pwaIosStep')),
    el('li', '', t('settings.clients.pwaAndroidStep')),
  );
  guide.append(summary, list);
  card.append(guide);

  return card;
}

function renderBrowserExtensionCard(): HTMLElement {
  const card = el('section', 'cc-card');
  card.id = 'clientsBrowserCard';

  const status = state.browserStatus;
  const clients = status?.clients
    ?? (state.devices?.sources?.browsers.state === 'ok' ? state.devices.sources.browsers.value : []);
  const count = clients.length;
  const primary = clients[0];
  const extVersion = primary?.ext_version || status?.servedExtVersion || '';
  const protoVersion = (primary && 'protocol_version' in primary ? primary.protocol_version : undefined)
    ?? status?.clientProtocolVersion;
  const caps = new Set((primary?.capabilities ?? status?.capabilities ?? []).map(String));
  const devtoolsReady = caps.has('devtools_console') && caps.has('js_debugger');

  const head = el('div', 'cc-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'cc-card__title', t('settings.clients.browserTitle')),
    el('p', 'cc-card__desc', t('settings.clients.browserDesc')),
  );
  const meta = el('div', 'cc-card__meta');
  meta.append(el(
    'span',
    `cc-badge ${count > 0 ? 'cc-badge--ok' : ''}`,
    count > 0
      ? t('settings.clients.browserCount', { count: String(count) })
      : t('settings.browserOffline'),
  ));
  if (extVersion) meta.append(el('span', 'cc-badge', `v${extVersion}`));
  if (protoVersion) {
    meta.append(el('span', 'cc-badge', t('settings.browserProtocolTpl', { version: String(protoVersion) })));
  }
  if (devtoolsReady) {
    meta.append(el('span', 'cc-badge cc-badge--ok', t('settings.browserDevtoolsReady')));
  }
  head.append(titleWrap, meta);
  card.append(head);

  const actions = el('div', 'cc-actions-row');
  actions.append(
    createButton({
      label: t('settings.clients.browserInstallBtn'),
      variant: 'primary',
      size: 'sm',
      onClick: () => {
        runtime().closeSettings?.();
        runtime().openBrowserExtensionModal?.();
      },
    }),
    createButton({
      label: t('settings.clients.browserBoundariesBtn'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => runtime().switchSettingsTab?.('access'),
    }),
  );
  card.append(actions);
  return card;
}

function renderDeveloperClientsCard(): HTMLElement {
  const card = el('section', 'cc-card');
  card.id = 'clientsDevCard';
  const head = el('div', 'cc-card__head');
  const titleWrap = el('div');
  titleWrap.append(
    el('h4', 'cc-card__title', t('settings.clients.devTitle')),
    el('p', 'cc-card__desc', t('settings.clients.devDesc')),
  );
  head.append(titleWrap);
  card.append(head);

  const grid = el('div', 'cc-dev-grid');

  // 1. Headless Node CLI
  const nodeSub = el('div', 'cc-subcard');
  nodeSub.append(
    el('h5', 'cc-subcard__title', t('settings.clients.nodeCliTitle')),
    el('p', 'ac-card__desc', t('settings.clients.nodeCliDesc')),
  );
  const nodeBar = el('div', 'cc-code-bar');
  const nodeCode = el('code', '', HEADLESS_NODE_CMD);
  nodeCode.dir = 'ltr';
  nodeBar.append(nodeCode);
  nodeSub.append(
    nodeBar,
    createButton({
      label: t('settings.clients.nodeCliBtn'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => openOverlay('resources/add'),
    }),
  );

  // 2. IDE / MCP / OpenAI Gateway
  const ideSub = el('div', 'cc-subcard');
  ideSub.append(
    el('h5', 'cc-subcard__title', t('settings.clients.ideMcpTitle')),
    el('p', 'ac-card__desc', t('settings.clients.ideMcpDesc')),
    createButton({
      label: t('settings.clients.ideMcpBtn'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => runtime().switchSettingsTab?.('integrations'),
    }),
  );

  // 3. TypeScript SDK
  const sdkSub = el('div', 'cc-subcard');
  sdkSub.append(
    el('h5', 'cc-subcard__title', t('settings.clients.sdkTitle')),
    el('p', 'ac-card__desc', t('settings.clients.sdkDesc')),
    el('pre', 'cc-code-block', SDK_SNIPPET),
    createButton({
      label: t('settings.clients.copyCmd'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => void copyCommand(SDK_SNIPPET),
    }),
  );

  grid.append(nodeSub, ideSub, sdkSub);
  card.append(grid);
  return card;
}

function render(doc: Document = activeDoc): void {
  const root = doc.getElementById('clientsCenterRoot');
  if (!root) return;
  const store = getDevicesStore();
  root.replaceChildren(
    renderHero(store),
    renderDesktopCard(),
    renderMobilePwaCard(store),
    renderBrowserExtensionCard(),
    renderDeveloperClientsCard(),
  );
}

async function refreshClientsData(store: DevicesStore): Promise<void> {
  const currentGen = generation;
  abortController?.abort();
  abortController = new AbortController();
  const signal = abortController.signal;
  const api = runtime().Api;

  const [archRes, desktopRes, healthRes, remoteRes, browserRes] = await Promise.allSettled([
    stgResolveArch(),
    api?.desktop?.status ? api.desktop.status('', { signal, os: 'all' }) : Promise.resolve(null),
    api?.health?.info ? api.health.info({ signal }) : Promise.resolve(null),
    store.client.remoteAccessStatus ? store.client.remoteAccessStatus(signal) : Promise.resolve(null),
    api?.browser?.status ? api.browser.status() : Promise.resolve(null),
  ]);

  if (currentGen !== generation || signal.aborted) return;
  state.arch = archRes.status === 'fulfilled' ? (archRes.value || '') : '';
  state.desktopStatus = desktopRes.status === 'fulfilled' ? (desktopRes.value ?? null) : null;
  state.desktopLoaded = true;
  state.health = healthRes.status === 'fulfilled' ? (healthRes.value ?? null) : null;
  state.remoteStatus = remoteRes.status === 'fulfilled' ? (remoteRes.value ?? null) : null;
  state.remoteLoaded = true;
  state.browserStatus = browserRes.status === 'fulfilled' ? (browserRes.value ?? null) : null;
  render(activeDoc);
}

export async function populateClientsTab(doc: Document = document): Promise<void> {
  const root = doc.getElementById('clientsCenterRoot');
  if (!root) return;
  activeDoc = doc;
  generation += 1;

  const store = getDevicesStore();
  unsubscribeStore?.();
  state.devices = store.snapshot();
  unsubscribeStore = store.subscribe((snapshot) => {
    state.devices = snapshot;
    render(doc);
  });

  if (!languageListener) {
    languageListener = () => render(activeDoc);
    window.addEventListener('tofu:language-change', languageListener);
  }
  if (!webInstallListener) {
    webInstallListener = () => render(activeDoc);
    webInstallChanges.addEventListener('change', webInstallListener);
  }

  render(doc);
  await refreshClientsData(store);
}

export function destroyClientsTab(): void {
  generation += 1;
  abortController?.abort();
  abortController = null;
  unsubscribeStore?.();
  unsubscribeStore = null;
  if (languageListener) {
    window.removeEventListener('tofu:language-change', languageListener);
    languageListener = null;
  }
  if (webInstallListener) {
    webInstallChanges.removeEventListener('change', webInstallListener);
    webInstallListener = null;
  }
}

export function resetClientsCenterForTests(): void {
  destroyClientsTab();
  state = initialState();
}
