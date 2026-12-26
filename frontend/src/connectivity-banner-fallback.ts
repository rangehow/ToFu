/**
 * Lightweight zero-dependency inline fallback for `#tofu-connectivity-host`.
 *
 * Used ONLY when the lazy `connectivity-banner-host` Vite chunk fails to fetch
 * (e.g. during a backend outage or immediately after a deploy rotates chunk
 * hashes), ensuring offline, storage-unavailable, and session-expired banners
 * stay visible with a working Reload action instead of self-bricking.
 */

export const CONNECTIVITY_HOST_ID = 'tofu-connectivity-host';
export const AUTH_EXPIRED_BANNER_ID = 'auth-expired-banner';

function promoteFallbackTopLayer(doc: Document, host: HTMLElement): void {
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

export function mountConnectivityBannerFallback(
  doc: Document,
  banner: HTMLElement,
): HTMLElement {
  let host = doc.getElementById(CONNECTIVITY_HOST_ID);
  if (!host) {
    host = doc.createElement('div');
    host.id = CONNECTIVITY_HOST_ID;
    host.className = 'tofu-connectivity-host';
    host.setAttribute('data-tofu-fallback-host', 'true');
    const target = doc.body ?? doc.documentElement;
    target?.prepend(host);
  }
  promoteFallbackTopLayer(doc, host);
  if (banner.parentElement !== host) {
    host.append(banner);
  }
  return host;
}

export function cleanupConnectivityHostFallback(doc: Document): void {
  const host = doc.getElementById(CONNECTIVITY_HOST_ID);
  if (host && host.childElementCount === 0) {
    host.remove();
  }
}

export interface AuthExpiredBannerFallbackOptions {
  readonly document?: Document;
  readonly onReload?: () => void;
}

export function showAuthExpiredBannerFallback(
  options: AuthExpiredBannerFallbackOptions = {},
): HTMLElement {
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
    else doc.defaultView?.location.reload();
  });

  const dismissBtn = doc.createElement('button');
  dismissBtn.type = 'button';
  dismissBtn.className = 'tofu-connectivity-banner__btn';
  dismissBtn.textContent = isZh ? '稍后' : 'Dismiss';
  dismissBtn.addEventListener('click', () => {
    banner.remove();
    cleanupConnectivityHostFallback(doc);
  });

  actions.append(reloadBtn, dismissBtn);
  banner.append(text, actions);
  mountConnectivityBannerFallback(doc, banner);
  return banner;
}
