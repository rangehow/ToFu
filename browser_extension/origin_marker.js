/* Tofu Browser Bridge — origin marker.
 *
 * Stamps THIS extension's client id onto the Tofu web app document so the
 * frontend can pin browser automation to the browser the user is actually
 * typing in. Without the marker the server sees only an anonymous fleet of
 * polling devices (two computers, one account) and any of them can win
 * routing for a given call. Registered dynamically by background.js against
 * the configured server origin and base path prefix; runs in the ISOLATED
 * world while sharing the DOM attribute with the page. */
(() => {
  const ATTR = 'data-tofu-browser-bridge';
  let currentClientId = '';
  let currentServerUrl = '';

  const matchesServerBase = (serverUrl) => {
    if (!serverUrl) return false;
    try {
      const server = new URL(serverUrl);
      if (server.protocol !== 'http:' && server.protocol !== 'https:') return false;
      const page = new URL(window.location.href);
      if (page.origin !== server.origin) return false;
      const base = server.pathname.replace(/\/+$/, '');
      return !base || page.pathname === base || page.pathname.startsWith(base + '/');
    } catch (_) {
      return false;
    }
  };

  const sync = () => {
    const root = document.documentElement;
    if (!root) return;
    if (currentClientId && matchesServerBase(currentServerUrl)) {
      if (root.getAttribute(ATTR) !== currentClientId) {
        root.setAttribute(ATTR, currentClientId);
      }
    } else if (root.hasAttribute(ATTR)) {
      root.removeAttribute(ATTR);
    }
  };

  chrome.storage.local.get(['clientId', 'serverUrl'], (data) => {
    currentClientId = (data && typeof data.clientId === 'string') ? data.clientId : '';
    currentServerUrl = (data && typeof data.serverUrl === 'string') ? data.serverUrl : '';
    sync();
  });
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area !== 'local') return;
    if (changes.clientId) currentClientId = String(changes.clientId.newValue || '');
    if (changes.serverUrl) currentServerUrl = String(changes.serverUrl.newValue || '');
    if (changes.clientId || changes.serverUrl) sync();
  });
})();
