/**
 * Unified Connectivity Status Banner Host.
 *
 * Responsibility: owns one safe-area-aware stacked container at the top of the
 * viewport so backend offline, storage unavailable, boot reconnect, and
 * browser session-expiry banners never collide over fixed z-index coordinates
 * or inject raw crimson inline CSS.
 */
import { markSurface } from './surfaces/provenance';

export const CONNECTIVITY_HOST_ID = 'tofu-connectivity-host';
export const AUTH_EXPIRED_BANNER_ID = 'auth-expired-banner';

function promoteConnectivityTopLayer(doc: Document, host: HTMLElement): void {
  host.setAttribute('popover', 'manual');
  const popoverEl = host as HTMLElement & {
    showPopover?: () => void;
    hidePopover?: () => void;
  };
  if (typeof popoverEl.showPopover !== 'function') return;
  try {
    if (doc.querySelector('dialog[open]') && typeof popoverEl.hidePopover === 'function') {
      try { popoverEl.hidePopover(); } catch { /* not open yet */ }
    }
    popoverEl.showPopover();
  } catch {
    // Already open or unsupported in headless test DOM.
  }
}

export function ensureConnectivityHost(doc: Document): HTMLElement {
  let host = doc.getElementById(CONNECTIVITY_HOST_ID);
  if (!host) {
    host = doc.createElement('div');
    host.id = CONNECTIVITY_HOST_ID;
    host.className = 'tofu-connectivity-host';
    markSurface(host, 'connectivity-status', 'frontend/src/connectivity-banner-host.ts');
    doc.body.prepend(host);
  }
  promoteConnectivityTopLayer(doc, host);
  return host;
}

export function mountConnectivityBanner(doc: Document, banner: HTMLElement): void {
  const host = ensureConnectivityHost(doc);
  if (banner.parentElement !== host) {
    host.append(banner);
  }
}

export function cleanupConnectivityHostIfEmpty(doc: Document): void {
  const host = doc.getElementById(CONNECTIVITY_HOST_ID);
  if (host && host.childElementCount === 0) {
    host.remove();
  }
}

export interface AuthExpiredBannerOptions {
  readonly document?: Document;
  readonly reason?: string;
  readonly onReload?: () => void;
}

export function showAuthExpiredBanner(options: AuthExpiredBannerOptions = {}): HTMLElement {
  const doc = options.document ?? document;
  const existing = doc.getElementById(AUTH_EXPIRED_BANNER_ID);
  if (existing) return existing;

  const isZh = (doc.documentElement.lang || '').startsWith('zh');
  const banner = doc.createElement('div');
  banner.id = AUTH_EXPIRED_BANNER_ID;
  banner.className = 'tofu-connectivity-banner tofu-connectivity-banner--warning';
  banner.setAttribute('role', 'alert');
  banner.setAttribute('aria-live', 'assertive');

  const text = doc.createElement('span');
  text.className = 'tofu-connectivity-banner__text';
  const strong = doc.createElement('strong');
  strong.textContent = isZh ? '会话授权已过期' : 'Session expired';
  const desc = doc.createElement('span');
  desc.textContent = isZh
    ? ' — 请重新登录或刷新页面以恢复同步。'
    : ' — Sign in again or reload the page to resume sync.';
  text.append(strong, desc);

  const actions = doc.createElement('span');
  actions.className = 'tofu-connectivity-banner__actions';

  const reloadBtn = doc.createElement('button');
  reloadBtn.type = 'button';
  reloadBtn.className = 'tofu-connectivity-banner__btn tofu-connectivity-banner__btn--primary';
  reloadBtn.textContent = isZh ? '刷新页面' : 'Reload';
  reloadBtn.addEventListener('click', () => {
    if (options.onReload) options.onReload();
    else window.location.reload();
  });

  const dismissBtn = doc.createElement('button');
  dismissBtn.type = 'button';
  dismissBtn.className = 'tofu-connectivity-banner__btn';
  dismissBtn.textContent = isZh ? '稍后' : 'Dismiss';
  dismissBtn.addEventListener('click', () => {
    banner.remove();
    cleanupConnectivityHostIfEmpty(doc);
  });

  actions.append(reloadBtn, dismissBtn);
  banner.append(text, actions);
  mountConnectivityBanner(doc, banner);
  return banner;
}
