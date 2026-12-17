/** Settings browser access. Use only the credential-free web QR, never a
 * mobile login link or app deep link. The browser owns shortcuts and copy.
 */
import {resolvePath} from '../../api/transport';
import {escapeHtml} from '../../html-safety';
import {t} from '../../i18n';
import {createButton} from '../../ui';
import type {RemoteAccessStatus} from '../devices/remote_access';
import type {SettingsReadSession} from './panel-read-session';

function webBase(raw: string | undefined): URL | undefined {
  if (!raw) return;
  try {
    const url = new URL(raw);
    if (!/^https?:$/.test(url.protocol) || url.username || url.password || url.search || url.hash ||
        /^(?:127\.|0\.0\.0\.0$|\[::1?\]$)|(?:^|\.)localhost\.?$/i.test(url.hostname)) return;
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
  a.href = URL.createObjectURL(new Blob([text], {type: 'application/octet-stream'}));
  try { a.click(); }
  finally { URL.revokeObjectURL(a.href); }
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
