/** Settings desktop/mobile client presentation and browser platform projection.
 * Entry points: renderSettingsDesktopCard, renderSettingsClientInfo. Read-only
 * API completions use the common Settings session; markup policy stays here.
 */
import {resolvePath} from '../../api/transport';
import {goToWorkspace} from '../../application-shell/page-host';
import {createButton, createChoice} from '../../ui';
import {openDevicesOverlay} from '../devices/navigation';
import {clientLink} from '../devices/client-links';
import {featureRegistry} from '../../feature-registry';
import {escapeHtml} from '../../html-safety';
import {t} from '../../i18n';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';

export interface DesktopDownloadPick {
  url?: string;
  arch?: string;
  os?: string;
  label?: string;
  filename?: string;
  size?: number;
  version?: string;
  older_than_server?: boolean;
  format?: string;
  runtime_kind?: string;
  sha256?: string;
  server_commit?: string;
  build_fingerprint?: string;
  source?: string;
}

export interface RejectedDesktopDownload {
  os?: string;
  filename?: string;
  version?: string;
  source?: string;
  reason?: string;
  legacy?: boolean;
}

export interface DesktopStatus {
  download_url?: string;
  downloads?: DesktopDownloadPick[];
  rejected_downloads?: RejectedDesktopDownload[];
  distribution_status?:
    | 'ready'
    | 'outdated'
    | 'legacy_quarantined'
    | 'invalid_artifacts'
    | 'unavailable';
  visitor_os?: string;
  server_version?: string;
  installers_refreshing?: boolean;
}

interface ClientHealth {
  version?: string;
  mobile_client_url?: string;
  mobile_client_version?: string;
  ios_client_url?: string;
}
interface ClientRuntime {
  Api?: {
    desktop?: {status(arch?: string, options?: {signal?: AbortSignal; os?: string}): Promise<DesktopStatus | null>};
    health?: {info(options?: {signal?: AbortSignal}): Promise<ClientHealth | null>};
  };
  closeSettings?: () => void;
  _renderSettingsUpdatePill?: () => void;
}
const globals = () => featureRegistry as unknown as ClientRuntime;

function stgFmtDlSize(bytes: unknown): string {
  const n = Number(bytes);
  if (!isFinite(n) || n <= 0) return '';
  const mb = n / 1048576;
  return (mb >= 100 ? Math.round(mb) : Math.round(mb * 10) / 10) + ' MB';
}

/* Browser architecture informs only installer presentation. macOS UA strings
 * can report Intel on Apple Silicon, so unknown stays unknown (no guessed
 * recommendation). One page-lifetime promise also coalesces pending probes. */
let stgArch: Promise<string> | null = null;

function stgResolveArch(): Promise<string> {
  if (stgArch) return stgArch;
  const browser = (typeof navigator !== 'undefined' ? navigator : null) as
    (Navigator & {userAgentData?: {getHighEntropyValues?(hints: string[]): Promise<{architecture?: string}>}}) | null;
  stgArch = Promise.resolve().then(() => browser?.userAgentData?.getHighEntropyValues?.(['architecture']))
    .then(value => value?.architecture ? String(value.architecture) : '').catch(() => '');
  return stgArch;
}

/* getHighEntropyValues answers 'arm'/'x86'; the backend's picks say
 * 'arm64'/'x86_64'. Translate between the two vocabularies. */
function stgArchMatch(arch: string): string {
  const a = (arch || '').toLowerCase();
  if (a.indexOf('arm') === 0 || a === 'aarch64') return 'arm64';
  if (a === 'x86' || a === 'ia32' || a === 'x86_64' || a === 'amd64') return 'x86_64';
  return '';
}

/* OS glyph for the platform slot — the SAME slot the mobile card gives
 * Android/iOS, so both cards read as one component. */
function stgDesktopOsIcon(osKey: string | undefined): string {
  if (osKey === 'macos') {
    return '<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor">' +
      '<path d="M16.365 1.43c0 1.14-.46 2.2-1.21 3.02-.78.86-2.05 1.52-3.13 1.44-.14-1.1.42-2.26 1.13-3.02.79-.85 2.14-1.46 3.21-1.44zM20.94 17.1c-.57 1.3-.84 1.88-1.57 3.03-1.02 1.6-2.46 3.6-4.25 3.6-1.59.02-2-.99-4.16-.98-2.16.01-2.61 1-4.2.98-1.79-.02-3.16-1.82-4.18-3.42C.71 17.26.36 13.07 1.75 10.8c1.03-1.68 2.66-2.66 4.19-2.66 1.56 0 2.54.99 3.83.99 1.25 0 2.01-.99 3.82-.99 1.36 0 2.8.74 3.83 2.02-3.37 1.85-2.82 6.65.52 7.94z"/></svg>';
  }
  if (osKey === 'windows') {
    return '<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor">' +
      '<path d="M3 5.7l7.2-1v6.8H3zM11.3 4.6L21 3.2v8.3h-9.7zM3 12.5h7.2v6.8l-7.2-1zM11.3 12.5H21v8.3l-9.7-1.4z"/></svg>';
  }
  if (osKey === 'linux') {
    return '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
      '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M7 9l3 3-3 3"/><path d="M12.5 15H17"/></svg>';
  }
  return '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
    '<rect x="3" y="4" width="18" height="13" rx="2"/><path d="M9 21h6"/><path d="M12 17v4"/></svg>';
}

const platforms = {
  windows: {name: 'Windows', bundle: 'Windows ZIP', formats: ['zip']},
  macos: {name: 'macOS', bundle: 'macOS DMG', formats: ['dmg']},
  linux: {name: 'Linux', bundle: 'Linux', formats: ['tar.gz', 'deb']},
};
type Platform = keyof typeof platforms;
function platform(os?: string): Platform | undefined {
  return os && Object.hasOwn(platforms, os) ? os as Platform : undefined;
}

/** Only link the native distribution route. Never turn a rejected filename,
 * release index, stale legacy response or arbitrary host URL into a download. */
function downloadLink(p: DesktopDownloadPick, target: Platform): string {
  const {format, filename, url} = p;
  if (!url || p.os !== target || p.runtime_kind !== 'rust-native' ||
      !format || !platforms[target].formats.includes(format) ||
      !filename?.toLowerCase().endsWith('.' + format) || /[/\\]/.test(filename) ||
      !/^[a-f\d]{64}$/i.test(p.sha256 || '')) return '';
  try {
    const parsed = new URL(url, location.href);
    if (!/^https?:$/.test(parsed.protocol) || parsed.search || parsed.hash ||
        decodeURIComponent(parsed.pathname) !== '/api/v4/desktop/download/' + filename) return '';
    return resolvePath(`/api/v4/desktop/download/${encodeURIComponent(filename)}`);
  } catch {
    return '';
  }
}

function downloadRow(p: DesktopDownloadPick, link: string, recommend: boolean, d: DesktopStatus): string {
  const facts = [p.version && 'v' + p.version, 'Rust · ' + p.format?.toUpperCase(),
    stgFmtDlSize(p.size), 'SHA-256 ' + p.sha256?.slice(0, 8) + '…'].filter(Boolean).join(' · ');
  const title = [p.filename, 'SHA-256 ' + p.sha256, p.server_commit].filter(Boolean).join(' · ');
  const older = p.older_than_server
    ? t(d.installers_refreshing ? 'settings.desktopOlderRefreshing' : 'settings.desktopOlder',
      {version: p.version || '?', server: d.server_version || '?'}).replace(/^⚠️\s*/, '') : '';
  return `<div><a class="stg-mobile-row stg-desktop-row" href="${escapeHtml(link)}"
      target="_blank" rel="noopener noreferrer" title="${escapeHtml(title)}">
    <span class="stg-mobile-platform" aria-hidden="true">${stgDesktopOsIcon(p.os)}</span>
    <span class="stg-desktop-details">
      <span class="stg-mobile-name">${escapeHtml(p.label || p.arch || p.filename || '')}</span>
      <span class="stg-mobile-version">${escapeHtml(facts)}</span>
      ${recommend && !older ? '<span class="stg-desktop-rec">' + escapeHtml(t('settings.desktopRecommend')) + '</span>' : ''}
    </span>
    <span class="stg-mobile-get">${escapeHtml(t('settings.mobileDownload'))} ↓</span>
  </a>${older ? '<p class="stg-desktop-older">' + escapeHtml(older) + '</p>' : ''}</div>`;
}

export function stgDownloadLinks(d: DesktopStatus | null, arch: string, target = platform(d?.visitor_os)): string {
  if (!d) return escapeHtml(t('settings.clientReadError'));
  if (!target) return escapeHtml(t('settings.desktopPlatform'));
  const rejected = (d.rejected_downloads ?? []).filter(r => r?.filename && (!r.os || r.os === target));
  const picks = (d.downloads ?? []).flatMap(p => {
    const link = p && downloadLink(p, target);
    return link && !rejected.some(r => r.filename === p.filename) ? [{p, link}] : [];
  });
  const want = target === d.visitor_os && stgArchMatch(arch);
  const html: string[] = [];
  if (picks.length) {
    html.push('<div class="stg-desktop-downloads">', ...picks.map(({p, link}) =>
      downloadRow(p, link, picks.length > 1 && p.arch === want, d)), '</div>');
    if (target === 'windows') html.push('<p class="stg-desktop-tip">', escapeHtml(t('settings.desktopWindowsTip')), '</p>');
  } else {
    html.push('<div class="stg-desktop-status-card" data-distribution-status="',
      escapeHtml(d.distribution_status || 'unavailable'), '"><strong>',
      escapeHtml(t('settings.desktopEmpty', {package: platforms[target].bundle})),
      '</strong><span>', escapeHtml(t('settings.desktopWeb')), '</span></div>');
  }
  if (rejected.length) {
    html.push('<details class="stg-desktop-blocked"><summary class="ui-disclosure">',
      escapeHtml(t('settings.desktopBlocked')), ' (', String(rejected.length), ')</summary>',
      ...rejected.map(r => '<div><code>' + escapeHtml(r.filename || '') + '</code> · ' +
        escapeHtml(t(r.legacy ? 'settings.desktopLegacy' : 'settings.desktopInvalid')) + '</div>'),
      '</details>');
  }
  const page = clientLink(d.download_url);
  if (page) html.push('<a class="stg-desktop-all" href="', escapeHtml(page),
    '" target="_blank" rel="noopener noreferrer">', escapeHtml(t('settings.desktopDownloadAll')), '</a>');
  return html.join('');
}

function resourceButton(id: string, label: string, path: string, session: SettingsReadSession | null) {
  const button = createButton({label, wrap: true, variant: path === 'resources' ? 'secondary' : 'primary',
    onClick: () => {
      if (session && !session.isCurrent()) return;
      globals().closeSettings?.();
      if (path === 'resources') goToWorkspace(path);
      else openDevicesOverlay(path);
    }});
  button.id = id;
  return button;
}

export function renderSettingsDesktopCard(session = currentSettingsReadSession()): void {
  const rows = document.getElementById('settingsDesktopRows');
  const controls = document.getElementById('settingsDesktopPlatforms');
  const actions = document.getElementById('settingsDesktopActions');
  if (!rows || !controls || !actions) return;
  actions.replaceChildren(resourceButton('settingsDesktopHub', t('settings.desktopHub'), 'resources', session),
    resourceButton('settingsDesktopPair', t('settings.desktopPair'), 'resources/add', session));
  let selected: Platform | undefined;
  let revision = 0;
  const current = () => (!session || session.isCurrent()) && document.getElementById('settingsDesktopRows') === rows
    && controls.contains(refresh);
  const load = async () => {
    if (!current()) return;
    const request = ++revision;
    rows.textContent = t('settings.loading');
    refresh.disabled = true;
    try {
      const [arch, d] = await Promise.all([stgResolveArch(),
        globals().Api?.desktop?.status('', {signal: session?.scope.signal, os: selected})]);
      if (!current() || request !== revision) return;
      if (!selected) {
        selected = platform(d?.visitor_os);
        for (const input of controls.querySelectorAll('input')) input.checked = input.value === selected;
      }
      rows.innerHTML = stgDownloadLinks(d ?? null, arch, selected);
    } catch {
      if (current() && request === revision) rows.textContent = t('settings.clientReadError');
    } finally {
      if (current() && request === revision) refresh.disabled = false;
    }
  };
  const refresh = createButton({label: t('settings.clientRefresh'), size: 'sm', onClick: () => void load()});
  refresh.id = 'settingsDesktopRefresh';
  controls.replaceChildren(...Object.entries(platforms).map(([value, {name}]) =>
    createChoice({type: 'radio', name: 'desktopPlatform', label: name, value, onChange: checked => {
      if (checked) { selected = platform(value); void load(); }
    }}).el), refresh);
  void load();
}

function projectMobileClient(card: HTMLElement, data: ClientHealth | null | undefined): void {
  const android = clientLink(data?.mobile_client_url);
  const ios = clientLink(data?.ios_client_url);
  for (const [key, url, unavailable] of [
    ['Android', android, t('settings.mobileNoApk')], ['Ios', ios, t('settings.mobileComingSoon')],
  ] as const) {
    const row = card.querySelector<HTMLAnchorElement>('#settingsMobile' + key);
    const badge = card.querySelector<HTMLElement>('#settingsMobile' + key + 'Badge');
    if (!row || !badge) continue;
    if (url) {
      row.href = url;
      row.target = '_blank';
      row.title = t('settings.mobileClientTitle');
    } else {
      row.removeAttribute('href');
      row.removeAttribute('target');
      row.removeAttribute('title');
    }
    badge.className = url ? 'stg-mobile-get' : 'stg-mobile-soon';
    badge.textContent = url ? t('settings.mobileDownload') + ' ↓' : data ? unavailable : '';
  }
  const version = card.querySelector<HTMLElement>('#settingsMobileAndroidVersion');
  if (version) version.textContent = android && data?.mobile_client_version ? 'v' + data.mobile_client_version : '';
}

export function renderSettingsClientInfo(session: SettingsReadSession): void {
  const card = document.getElementById('settingsMobileCard');
  const actions = document.getElementById('settingsMobileActions');
  const rows = document.getElementById('settingsMobileRows');
  const bridge = globals();
  const load = async () => {
    if (!session.isCurrent()) return;
    refresh.disabled = true;
    if (rows) rows.hidden = true;
    message.textContent = t('settings.loading');
    let data: ClientHealth | null | undefined;
    try { data = await bridge.Api?.health?.info({signal: session.scope.signal}); }
    catch { data = null; }
    if (!session.isCurrent() || document.getElementById('settingsMobileCard') !== card) return;
    if (card) projectMobileClient(card, data);
    refresh.disabled = false;
    if (rows) rows.hidden = !data;
    message.textContent = data ? '' : t('settings.clientReadError');
    if (!data) return;
    const version = document.getElementById('settingsVersion');
    if (version) version.textContent = data.version ? 'v' + data.version : '';
    const updateVersion = document.getElementById('settingsUpdateVersion');
    if (updateVersion) updateVersion.textContent = data.version
      ? t('settings.updateCurrent', {version: data.version}) : '';
    bridge._renderSettingsUpdatePill?.();
  };
  const message = document.createElement('div');
  message.setAttribute('role', 'status');
  const refresh = createButton({label: t('settings.clientRefresh'), size: 'sm', onClick: () => void load()});
  actions?.replaceChildren(refresh, resourceButton('settingsMobileConnect', t('settings.mobileConnect'), 'resources/remote', session));
  card?.querySelector('[role="status"]')?.remove();
  card?.append(message);
  void load();
}
