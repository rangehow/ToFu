/** Settings browser access. Use only the credential-free web QR, never a
 * mobile login link or app deep link. The browser owns shortcuts and copy.
 */
import {resolvePath} from '../../api/transport';
import {copyTextToClipboard} from '../../core/clipboard';
import {featureRegistry} from '../../feature-registry';
import {escapeHtml} from '../../html-safety';
import {t} from '../../i18n';
import {createButton} from '../../ui';
import {openDevicesOverlay} from '../devices/navigation';
import type {RemoteAccessStatus} from '../devices/remote_access';
import type {SettingsReadSession} from './panel-read-session';

export type ClientAccessDestination = 'chat' | 'resources';

function parseIpv4(host: string): [number, number, number, number] | undefined {
  const parts = host.split('.');
  if (parts.length !== 4) return;
  const octets: number[] = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part) || (part.length > 1 && part.startsWith('0'))) return;
    const value = Number(part);
    if (value > 255) return;
    octets.push(value);
  }
  return [octets[0], octets[1], octets[2], octets[3]];
}

function parseIpv6(host: string): number[] | undefined {
  const bare = host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
  if (!bare.includes(':')) return;
  const halves = bare.split('::');
  if (halves.length > 2) return;
  const parseSide = (side: string, allowIpv4Tail: boolean): number[] | undefined => {
    if (!side) return [];
    const tokens = side.split(':');
    const out: number[] = [];
    for (let i = 0; i < tokens.length; i += 1) {
      const token = tokens[i];
      if (allowIpv4Tail && i === tokens.length - 1 && token.includes('.')) {
        const v4 = parseIpv4(token);
        if (!v4) return;
        out.push((v4[0] << 8) | v4[1], (v4[2] << 8) | v4[3]);
      } else {
        if (!/^[0-9a-f]{1,4}$/.test(token)) return;
        out.push(parseInt(token, 16));
      }
    }
    return out;
  };
  const left = parseSide(halves[0], halves.length === 1);
  if (!left) return;
  if (halves.length === 1) return left.length === 8 ? left : undefined;
  const right = parseSide(halves[1], true);
  if (!right || left.length + right.length >= 8) return;
  return [...left, ...new Array<number>(8 - left.length - right.length).fill(0), ...right];
}

/** Reject localhost, IPv4 loopback (127.0.0.0/8) / this-network (0.0.0.0/8),
 * IPv6 :: and ::1, and IPv4-mapped IPv6 (::ffff:0:0/96) wrapping those ranges.
 * Mirrors `tofu_contracts::net::is_loopback_or_mapped` plus unspecified/0/8.
 */
export function isLocalOrUnspecifiedHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  if (!host || /(?:^|\.)localhost\.?$/.test(host)) return true;
  const v4 = parseIpv4(host);
  if (v4) return v4[0] === 127 || v4[0] === 0;
  const v6 = parseIpv6(host);
  if (!v6) return false;
  if (v6[0] || v6[1] || v6[2] || v6[3] || v6[4]) return false;
  if (v6[5] === 0 && v6[6] === 0 && v6[7] <= 1) return true;
  if (v6[5] === 0xffff) {
    const firstOctet = v6[6] >> 8;
    return firstOctet === 127 || firstOctet === 0;
  }
  return false;
}

export function webBase(raw: string | undefined): URL | undefined {
  if (!raw) return;
  try {
    const url = new URL(raw);
    if (!/^https?:$/.test(url.protocol) || url.username || url.password || url.search || url.hash ||
        isLocalOrUnspecifiedHost(url.hostname)) return;
    return url;
  } catch {
    return;
  }
}

export function buildClientAccessUrl(base: URL, dest: ClientAccessDestination): string {
  return dest === 'resources' ? new URL('#/resources', base).href : base.href;
}

export function downloadClientShortcut(
  url: string,
  os: 'Windows' | 'macOS',
  dest: ClientAccessDestination = 'chat',
): void {
  const mac = os === 'macOS';
  const text = mac
    ? '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>URL</key><string>' +
      escapeHtml(url) + '</string></dict></plist>'
    : '[InternetShortcut]\r\nURL=' + url + '\r\n';
  const a = document.createElement('a');
  const stem = dest === 'resources' ? 'Tofu-Resources' : 'Tofu';
  a.download = `${stem}.${mac ? 'webloc' : 'url'}`;
  const href = URL.createObjectURL(new Blob([text], {type: 'application/octet-stream'}));
  a.href = href;
  try {
    a.click();
  } catch (error) {
    URL.revokeObjectURL(href);
    throw error;
  }
  // Defer revocation past the click turn so browsers fetching blob downloads
  // asynchronously (Firefox/Safari) do not race against URL removal.
  setTimeout(() => URL.revokeObjectURL(href), 0);
}

function addressActions(
  baseUrl: URL,
  initialDest: ClientAccessDestination,
  onDestinationChange: (next: ClientAccessDestination) => void,
): HTMLElement {
  let dest: ClientAccessDestination = initialDest;
  const body = document.createElement('div');
  body.className = 'stg-client-address';

  const destBar = document.createElement('div');
  destBar.className = 'stg-client-dest-bar';
  destBar.setAttribute('role', 'group');
  destBar.setAttribute('aria-label', t('settings.clientDestLabel'));
  const destLabel = document.createElement('span');
  destLabel.className = 'stg-client-dest-label';
  destLabel.textContent = t('settings.clientDestLabel');
  destBar.append(destLabel);

  const address = document.createElement('code');
  address.dir = 'ltr';
  const currentUrl = () => buildClientAccessUrl(baseUrl, dest);
  address.textContent = currentUrl();

  const destButtons: Array<{ id: ClientAccessDestination; btn: HTMLButtonElement }> = [];
  const syncDest = () => {
    address.textContent = currentUrl();
    for (const item of destButtons) {
      const active = item.id === dest;
      item.btn.classList.toggle('is-active', active);
      item.btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    }
  };
  for (const [id, labelKey] of [
    ['chat', 'settings.clientDestChat'],
    ['resources', 'settings.clientDestResources'],
  ] as const) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'stg-client-dest-btn';
    btn.dataset.clientDest = id;
    btn.textContent = t(labelKey);
    btn.addEventListener('click', () => {
      if (dest === id) return;
      dest = id;
      onDestinationChange(id);
      syncDest();
    });
    destButtons.push({ id, btn });
    destBar.append(btn);
  }
  syncDest();

  const actions = document.createElement('div');
  actions.className = 'stg-client-actions';
  const copy = createButton({label: t('devicesPage.wizard.copy'), size: 'sm', onClick: async () => {
    const url = currentUrl();
    const ok = await copyTextToClipboard(url);
    if (ok) {
      copy.textContent = t('devicesPage.wizard.copied');
    } else if (address.isConnected) {
      window.getSelection()?.selectAllChildren(address);
      copy.textContent = t('settings.clientCopyManually');
    }
  }});
  actions.append(copy);
  const platforms = /Macintosh/.test(navigator.userAgent) ? ['macOS', 'Windows'] as const : ['Windows', 'macOS'] as const;
  for (const os of platforms) {
    actions.append(createButton({label: t('settings.clientShortcut', {os}), size: 'sm', wrap: true,
      onClick: () => downloadClientShortcut(currentUrl(), os, dest)}));
  }
  body.append(destBar, address, actions);
  return body;
}

function buildLocalOnlyFallback(session: SettingsReadSession): HTMLElement {
  const box = document.createElement('div');
  box.className = 'stg-client-local-empty';
  const text = document.createElement('span');
  text.textContent = t('settings.clientLocalOnlyHint');
  const openRemote = createButton({
    label: t('settings.clientOpenRemoteQr'),
    variant: 'secondary',
    size: 'sm',
    wrap: true,
    onClick: () => {
      if (!session.isCurrent()) return;
      (featureRegistry as unknown as { closeSettings?: () => void }).closeSettings?.();
      openDevicesOverlay('resources/remote');
    },
  });
  openRemote.dataset.clientOpenRemote = 'true';
  box.append(text, openRemote);
  return box;
}

export function renderClientAccess(session: SettingsReadSession): (() => void) | undefined {
  const panel = document.getElementById('settingsClientAccess');
  if (!panel) return;
  const local = webBase(new URL(resolvePath('/'), location.origin).href);
  let selectedDest: ClientAccessDestination = 'chat';
  const show = (status?: RemoteAccessStatus, settled = false) => {
    if (!session.isCurrent() || !panel.isConnected) return;
    const publicLink = status?.runtime?.state === 'running' ? status.connect : null;
    const link = local && local.href === webBase(status?.lan?.url)?.href
      ? status?.lan : webBase(publicLink?.url) ? publicLink : status?.lan;
    const base = webBase(link?.url);
    // A reverse proxy may be the only reachable way into this Home. Preserve
    // its path, and never attach a QR for a different host to this address.
    const url = local ?? base;
    panel.replaceChildren();
    if (!url) {
      if (!settled) {
        panel.hidden = true;
        delete panel.dataset.clientAccessState;
        return;
      }
      panel.hidden = false;
      panel.dataset.clientAccessState = 'local-only';
      panel.append(buildLocalOnlyFallback(session));
      return;
    }
    panel.hidden = false;
    panel.dataset.clientAccessState = 'ready';
    const same = url.href === base?.href;
    if (same && link?.web_qr?.startsWith('data:image/png;base64,')) {
      const image = document.createElement('img');
      image.src = link.web_qr;
      image.alt = t('settings.clientScan');
      panel.append(image);
    }
    const body = addressActions(url, selectedDest, (next) => { selectedDest = next; });
    if (panel.childElementCount) {
      const hint = document.createElement('strong');
      hint.textContent = t(link === status?.lan ? 'settings.clientScanLan' : 'settings.clientScan');
      body.prepend(hint);
    }
    panel.append(body);
  };
  show(undefined, false);
  const load = async () => {
    const {createDevicesClient} = await import('../devices/client');
    if (!session.isCurrent()) return;
    const status = await createDevicesClient().remoteAccessStatus?.(session.scope.signal);
    show(status, true);
  };
  // Tunnel probes are only needed when the user reaches this card.
  let pending = false;
  const read = () => {
    if (!session.isCurrent() || pending) return;
    pending = true;
    void load().catch(() => show(undefined, true)).finally(() => { pending = false; });
  };
  const card = panel.closest('.stg-mobile-card');
  if (!card || typeof IntersectionObserver === 'undefined') {
    read();
    return read;
  }
  const observer = new IntersectionObserver(entries => {
    if (!entries.some(entry => entry.isIntersecting)) return;
    observer.disconnect();
    read();
  });
  observer.observe(card);
  session.scope.add(() => observer.disconnect());
  return read;
}
