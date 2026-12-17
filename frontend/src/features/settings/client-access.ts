/** Settings browser access. Use only the credential-free web QR, never a
 * mobile login link or app deep link. The browser owns shortcuts and copy.
 */
import {resolvePath} from '../../api/transport';
import {escapeHtml} from '../../html-safety';
import {t} from '../../i18n';
import {createButton} from '../../ui';
import type {RemoteAccessStatus} from '../devices/remote_access';
import type {SettingsReadSession} from './panel-read-session';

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
function isLocalOrUnspecifiedHost(hostname: string): boolean {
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

function webBase(raw: string | undefined): URL | undefined {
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

function shortcut(url: string, os: 'Windows' | 'macOS') {
  const mac = os === 'macOS';
  const text = mac
    ? '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>URL</key><string>' +
      escapeHtml(url) + '</string></dict></plist>'
    : '[InternetShortcut]\r\nURL=' + url + '\r\n';
  const a = document.createElement('a');
  a.download = 'Tofu-Resources.' + (mac ? 'webloc' : 'url');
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

function addressActions(url: string): HTMLElement {
  const body = document.createElement('div');
  body.className = 'stg-client-address';
  const address = document.createElement('code');
  address.dir = 'ltr';
  address.textContent = url;
  const actions = document.createElement('div');
  actions.className = 'stg-client-actions';
  const copy = createButton({label: t('devicesPage.wizard.copy'), size: 'sm', onClick: async () => {
    try {
      await navigator.clipboard.writeText(url);
      copy.textContent = t('devicesPage.wizard.copied');
    } catch {
      if (!address.isConnected) return;
      const selection = window.getSelection();
      selection?.selectAllChildren(address);
      // HTTP LAN pages generally have no async clipboard.
      const ok = document.execCommand?.('copy');
      copy.textContent = t(ok ? 'devicesPage.wizard.copied' : 'settings.clientCopyManually');
    }
  }});
  actions.append(copy);
  const platforms = /Macintosh/.test(navigator.userAgent) ? ['macOS', 'Windows'] as const : ['Windows', 'macOS'] as const;
  for (const os of platforms) {
    actions.append(createButton({label: t('settings.clientShortcut', {os}), size: 'sm', wrap: true,
      onClick: () => shortcut(url, os)}));
  }
  body.append(address, actions);
  return body;
}

export function renderClientAccess(session: SettingsReadSession): (() => void) | undefined {
  const panel = document.getElementById('settingsClientAccess');
  if (!panel) return;
  const local = webBase(new URL(resolvePath('/'), location.origin).href);
  const show = (status?: RemoteAccessStatus) => {
    if (!session.isCurrent() || !panel.isConnected) return;
    const publicLink = status?.runtime?.state === 'running' ? status.connect : null;
    const link = local && local.href === webBase(status?.lan?.url)?.href
      ? status?.lan : webBase(publicLink?.url) ? publicLink : status?.lan;
    const base = webBase(link?.url);
    // A reverse proxy may be the only reachable way into this Home. Preserve
    // its path, and never attach a QR for a different host to this address.
    const url = local ?? base;
    panel.replaceChildren();
    panel.hidden = !url;
    if (!url) return;
    const same = url.href === base?.href;
    if (same && link?.web_qr?.startsWith('data:image/png;base64,')) {
      const image = document.createElement('img');
      image.src = link.web_qr;
      image.alt = t('settings.clientScan');
      panel.append(image);
    }
    const body = addressActions(new URL('#/resources', url).href);
    if (panel.childElementCount) {
      const hint = document.createElement('strong');
      hint.textContent = t(link === status?.lan ? 'settings.clientScanLan' : 'settings.clientScan');
      body.prepend(hint);
    }
    panel.append(body);
  };
  show();
  const load = async () => {
    const {createDevicesClient} = await import('../devices/client');
    if (!session.isCurrent()) return;
    const status = await createDevicesClient().remoteAccessStatus?.(session.scope.signal);
    show(status);
  };
  // Tunnel probes are only needed when the user reaches this card.
  let pending = false;
  const read = () => {
    if (!session.isCurrent() || pending) return;
    pending = true;
    void load().catch(() => show()).finally(() => { pending = false; });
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
